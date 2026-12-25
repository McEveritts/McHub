//! `/music/history` Chronological listening history page with pure-Rust timezone-exact day
//! grouping, search filter, single-entry deletion, and clear-all confirmation.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicPlayHistoryEntry, MusicPlayHistoryPage, MusicTrack, MusicTrackFavoriteRequest,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_put, encode_uri_component, get_json_cancellable, RequestCanceler,
};
use crate::components::Callout;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, ExplicitBadge, FavoriteButton, MusicArtwork, MusicBackLink,
    MusicEmptyState, TrackMenu,
};
use crate::music::state::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicPageHeader, NowPlayingBars};
use crate::pages::music::for_you::{classify_api_error, PersonalError, PersonalErrorBanner};
use crate::pages::music::library::{count_label, LibraryLoadFailed};
use crate::pages::music::replay::{browser_tz_offset_min, clamp_tz_offset_min};
use crate::pages::tube_views::go;

/// Default history page size requested per batch.
pub const HISTORY_PAGE_LIMIT: usize = 50;

const FULL_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Proleptic Gregorian civil calendar date (independent of JS Date / `chrono`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CivilDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

impl CivilDate {
    pub fn key(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn prev_day(self) -> Self {
        let days = days_from_civil(
            i64::from(self.year),
            i64::from(self.month),
            i64::from(self.day),
        );
        civil_from_days(days - 1)
    }
}

/// Local calendar date + wall-clock hour/minute in the user's timezone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalDateTime {
    pub date: CivilDate,
    pub hour: u32,
    pub minute: u32,
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (inverse of [`days_from_civil`]).
fn civil_from_days(z: i64) -> CivilDate {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    CivilDate {
        year: year as i32,
        month: m as u32,
        day: d as u32,
    }
}

/// Parses an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)`) into Unix seconds.
pub fn parse_rfc3339_to_unix_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year: i32 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    let second: u32 = s.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        rest = after_dot.get(frac_len..)?;
    }

    let offset_secs: i64 = if rest.eq_ignore_ascii_case("z") {
        0
    } else {
        let sign: i64 = match rest.as_bytes().first().copied()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let tz_part = rest.get(1..)?;
        let (off_h_s, off_m_s) = match tz_part.len() {
            5 if tz_part.as_bytes()[2] == b':' => (&tz_part[0..2], &tz_part[3..5]),
            4 => (tz_part.get(0..2)?, tz_part.get(2..4)?),
            _ => return None,
        };
        let off_h: i64 = off_h_s.parse().ok()?;
        let off_m: i64 = off_m_s.parse().ok()?;
        if !(0..=23).contains(&off_h) || !(0..=59).contains(&off_m) {
            return None;
        }
        sign * (off_h * 3_600 + off_m * 60)
    };

    let days = days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    let secs_in_day = i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second.min(59));
    Some(days * 86_400 + secs_in_day - offset_secs)
}

/// Converts a Unix timestamp in seconds into local calendar date + wall clock for `tz_offset_min`
/// (signed minutes east of UTC).
pub fn unix_secs_to_local(unix_secs: i64, tz_offset_min: i32) -> LocalDateTime {
    let tz = i64::from(clamp_tz_offset_min(tz_offset_min));
    let shifted = unix_secs + tz * 60;
    let days = shifted.div_euclid(86_400);
    let rem = shifted.rem_euclid(86_400);
    let hour = (rem / 3_600) as u32;
    let minute = ((rem % 3_600) / 60) as u32;
    LocalDateTime {
        date: civil_from_days(days),
        hour,
        minute,
    }
}

/// Returns today's [`CivilDate`] in `tz_offset_min`.
pub fn today_local_date(tz_offset_min: i32) -> CivilDate {
    #[cfg(target_arch = "wasm32")]
    {
        let now_secs = (js_sys::Date::now() / 1000.0).floor() as i64;
        unix_secs_to_local(now_secs, tz_offset_min).date
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = tz_offset_min;
        CivilDate {
            year: 2026,
            month: 12,
            day: 22,
        }
    }
}

/// Formats a day section heading relative to `today` (`"Today"`, `"Yesterday"`,
/// `"December 18"`, or `"December 31, 2025"`).
pub fn format_day_heading(date: CivilDate, today: CivilDate) -> String {
    if date == today {
        return "Today".to_string();
    }
    if date == today.prev_day() {
        return "Yesterday".to_string();
    }
    let month = FULL_MONTHS
        .get(date.month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or("January");
    if date.year == today.year {
        format!("{month} {}", date.day)
    } else {
        format!("{month} {}, {}", date.day, date.year)
    }
}

/// Formats local wall-clock time as 12-hour clock (`"12:00 AM"`, `"8:05 AM"`, `"12:30 PM"`, `"11:45 PM"`).
pub fn format_local_time_12h(local: LocalDateTime) -> String {
    let (h12, suffix) = match local.hour {
        0 => (12, "AM"),
        1..=11 => (local.hour, "AM"),
        12 => (12, "PM"),
        h => (h - 12, "PM"),
    };
    format!("{h12}:{:02} {suffix}", local.minute)
}

/// One local-calendar-day bucket of play history entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryDayGroup {
    pub date_key: String,
    pub label: String,
    pub entries: Vec<MusicPlayHistoryEntry>,
}

/// Groups listening history entries by local calendar day in the user's timezone (`tz_offset_min`),
/// preserving the input order (newest-first) within and across days.
pub fn group_history_by_day(
    entries: &[MusicPlayHistoryEntry],
    tz_offset_min: i32,
    today_local: CivilDate,
) -> Vec<HistoryDayGroup> {
    let mut groups: Vec<HistoryDayGroup> = Vec::new();
    for entry in entries {
        let (date_key, label) = match parse_rfc3339_to_unix_secs(&entry.played_at) {
            Some(secs) => {
                let local = unix_secs_to_local(secs, tz_offset_min);
                (
                    local.date.key(),
                    format_day_heading(local.date, today_local),
                )
            }
            None => ("unknown".to_string(), "Earlier".to_string()),
        };

        if let Some(existing) = groups.iter_mut().find(|g| g.date_key == date_key) {
            existing.entries.push(entry.clone());
        } else {
            groups.push(HistoryDayGroup {
                date_key,
                label,
                entries: vec![entry.clone()],
            });
        }
    }
    groups
}

/// Builds the `/api/hub/music/history` request URL with pagination and optional search query.
pub fn build_history_url(cursor: Option<&str>, limit: usize, query: &str) -> String {
    let eff_limit = limit.clamp(1, 100);
    let mut url = format!("/api/hub/music/history?limit={eff_limit}");
    if let Some(c) = cursor.map(str::trim).filter(|c| !c.is_empty()) {
        url.push_str("&cursor=");
        url.push_str(&encode_uri_component(c));
    }
    let q = query.trim();
    if !q.is_empty() {
        url.push_str("&q=");
        url.push_str(&encode_uri_component(q));
    }
    url
}

/// Removes one entry by ID from an in-memory history list. Returns `true` if found.
pub fn remove_history_entry_in_place(items: &mut Vec<MusicPlayHistoryEntry>, id: i64) -> bool {
    let before = items.len();
    items.retain(|e| e.id != id);
    items.len() != before
}

/// Lifecycle state for `/music/history`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HistoryState {
    #[default]
    Loading,
    Ready {
        items: Vec<MusicPlayHistoryEntry>,
        next_cursor: Option<String>,
    },
    Empty {
        filtered: bool,
    },
    Error(PersonalError),
}

/// Classifies a fetched history page into `Ready` or `Empty`.
pub fn evaluate_history_state(page: MusicPlayHistoryPage, query: &str) -> HistoryState {
    if page.items.is_empty() {
        HistoryState::Empty {
            filtered: !query.trim().is_empty(),
        }
    } else {
        HistoryState::Ready {
            items: page.items,
            next_cursor: page.next_cursor,
        }
    }
}

/// Reactive data loader and mutation controller for `/music/history`.
#[derive(Clone, Copy)]
pub struct HistoryController {
    pub state: RwSignal<HistoryState>,
    pub query: RwSignal<String>,
    pub loading_more: RwSignal<bool>,
    pub deleting_id: RwSignal<Option<i64>>,
    pub confirm_clear: RwSignal<bool>,
    pub clearing: RwSignal<bool>,
    pub action_error: RwSignal<Option<PersonalError>>,
    canceler: StoredValue<RequestCanceler, LocalStorage>,
    more_canceler: StoredValue<RequestCanceler, LocalStorage>,
}

impl HistoryController {
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(HistoryState::Loading),
            query: RwSignal::new(String::new()),
            loading_more: RwSignal::new(false),
            deleting_id: RwSignal::new(None),
            confirm_clear: RwSignal::new(false),
            clearing: RwSignal::new(false),
            action_error: RwSignal::new(None),
            canceler: StoredValue::new_local(RequestCanceler::new()),
            more_canceler: StoredValue::new_local(RequestCanceler::new()),
        }
    }

    pub fn load(&self, query: String) {
        self.query.set(query.clone());
        // The list stays while the filter is typed.
        if !self
            .state
            .with_untracked(|s| matches!(s, HistoryState::Ready { .. }))
        {
            self.state.set(HistoryState::Loading);
        }
        self.loading_more.set(false);
        self.action_error.set(None);
        if let Some(mc) = self.more_canceler.try_get_value() {
            mc.abort();
        }
        let Some(canceler) = self.canceler.try_get_value() else {
            return;
        };
        let url = build_history_url(None, HISTORY_PAGE_LIMIT, &query);
        let this = *self;
        spawn_local(async move {
            let outcome = get_json_cancellable::<MusicPlayHistoryPage>(&url, &canceler).await;
            let Some(res) = outcome else {
                return;
            };
            let next = match res {
                Ok(page) => evaluate_history_state(page, &query),
                Err(err) => HistoryState::Error(classify_api_error(&err)),
            };
            let _ = this.state.try_set(next);
        });
    }

    pub fn load_more(&self) {
        if self.loading_more.get_untracked() {
            return;
        }
        let cursor = self.state.with_untracked(|s| match s {
            HistoryState::Ready { next_cursor, .. } => next_cursor.clone(),
            _ => None,
        });
        let Some(cursor) = cursor else { return };
        let Some(canceler) = self.more_canceler.try_get_value() else {
            return;
        };
        let q = self.query.get_untracked();
        let url = build_history_url(Some(&cursor), HISTORY_PAGE_LIMIT, &q);
        self.loading_more.set(true);
        self.action_error.set(None);
        let this = *self;
        spawn_local(async move {
            let outcome = get_json_cancellable::<MusicPlayHistoryPage>(&url, &canceler).await;
            let _ = this.loading_more.try_set(false);
            let Some(res) = outcome else {
                return;
            };
            match res {
                Ok(page) => {
                    let _ = this.state.try_update(|st| {
                        if let HistoryState::Ready { items, next_cursor } = st {
                            let existing_ids: std::collections::HashSet<i64> =
                                items.iter().map(|e| e.id).collect();
                            for entry in page.items {
                                if !existing_ids.contains(&entry.id) {
                                    items.push(entry);
                                }
                            }
                            *next_cursor = page.next_cursor;
                        }
                    });
                }
                Err(err) => {
                    let _ = this.action_error.try_set(Some(classify_api_error(&err)));
                }
            }
        });
    }

    pub fn delete_one(&self, entry_id: i64) {
        if self.deleting_id.get_untracked().is_some() || self.clearing.get_untracked() {
            return;
        }
        self.deleting_id.set(Some(entry_id));
        self.action_error.set(None);
        let url = format!("/api/hub/music/history/{entry_id}");
        let this = *self;
        let app = crate::app();
        spawn_local(async move {
            let res = api_delete::<serde_json::Value>(&url).await;
            let _ = this.deleting_id.try_set(None);
            match res {
                Ok(_) => {
                    let filtered = this
                        .query
                        .try_with_untracked(|q| !q.trim().is_empty())
                        .unwrap_or(false);
                    let _ = this.state.try_update(|st| {
                        let became_empty = match st {
                            HistoryState::Ready { items, .. } => {
                                remove_history_entry_in_place(items, entry_id);
                                items.is_empty()
                            }
                            _ => false,
                        };
                        if became_empty {
                            *st = HistoryState::Empty { filtered };
                        }
                    });
                    app.show_toast("ok", "Removed from listening history.");
                }
                Err(err) => {
                    let parsed = classify_api_error(&err);
                    app.show_toast("bad", &parsed.message);
                    let _ = this.action_error.try_set(Some(parsed));
                }
            }
        });
    }

    pub fn clear_all(&self) {
        if self.clearing.get_untracked() {
            return;
        }
        self.clearing.set(true);
        self.action_error.set(None);
        let this = *self;
        let app = crate::app();
        spawn_local(async move {
            let res = api_delete::<serde_json::Value>("/api/hub/music/history").await;
            let _ = this.clearing.try_set(false);
            let _ = this.confirm_clear.try_set(false);
            match res {
                Ok(_) => {
                    let _ = this.state.try_set(HistoryState::Empty { filtered: false });
                    app.show_toast("ok", "Listening history cleared.");
                }
                Err(err) => {
                    let parsed = classify_api_error(&err);
                    app.show_toast("bad", &parsed.message);
                    let _ = this.action_error.try_set(Some(parsed));
                }
            }
        });
    }

    pub fn abort(&self) {
        if let Some(c) = self.canceler.try_get_value() {
            c.abort();
        }
        if let Some(c) = self.more_canceler.try_get_value() {
            c.abort();
        }
    }
}

impl Default for HistoryController {
    fn default() -> Self {
        Self::new()
    }
}

#[component]
pub fn MusicHistoryPage() -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let controller = HistoryController::new();
    let draft_query = RwSignal::new(String::new());

    Effect::new(move |_| {
        controller.load(String::new());
    });

    on_cleanup(move || controller.abort());

    let has_items = Memo::new(move |_| {
        controller
            .state
            .with(|s| matches!(s, HistoryState::Ready { .. }))
    });

    // "120 plays over 9 days", as far as the list is loaded.
    let facts = Signal::derive(move || {
        controller.state.with(|s| match s {
            HistoryState::Ready { items, next_cursor } => {
                let tz = browser_tz_offset_min();
                let days = group_history_by_day(items, tz, today_local_date(tz)).len();
                format!(
                    "{}{} over {}",
                    if next_cursor.is_some() { "Last " } else { "" },
                    count_label(items.len() as u64, "play", "plays"),
                    count_label(days as u64, "day", "days"),
                )
            }
            _ => String::new(),
        })
    });

    view! {
        <section class="mu-section mu-p-history-page">
            <MusicBackLink fallback_href="/music" label="Listen Now" />
            <MusicPageHeader title="Listening History" facts=facts>
                <div class="mu-lib-head-actions">
                    <button
                        type="button"
                        class="af-v2-btn"
                        on:click=move |_| app.navigate("/music/replay")
                    >
                        <Icon name=IconName::Award class="af-icon--sm" />
                        <span>"View Replay"</span>
                    </button>
                    <Show when=move || has_items.get() && !controller.confirm_clear.get()>
                        <button
                            type="button"
                            class="af-v2-btn"
                            on:click=move |_| controller.confirm_clear.set(true)
                        >
                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                            <span>"Clear History"</span>
                        </button>
                    </Show>
                </div>
            </MusicPageHeader>

            <Show when=move || controller.confirm_clear.get()>
                <Callout
                    tone="warn"
                    title="Clear all listening history?"
                    body="This removes every play record from your history. Your library, playlists, favorites, and ratings stay untouched."
                >
                    <div class="mu-pill-bar">
                        <button
                            type="button"
                            class="af-v2-btn"
                            data-tone="bad"
                            disabled=move || controller.clearing.get()
                            on:click=move |_| controller.clear_all()
                        >
                            <span>
                                {move || if controller.clearing.get() { "Clearing…" } else { "Confirm Clear" }}
                            </span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn"
                            data-variant="ghost"
                            disabled=move || controller.clearing.get()
                            on:click=move |_| controller.confirm_clear.set(false)
                        >
                            "Cancel"
                        </button>
                    </div>
                </Callout>
            </Show>

            <div class="mu-p-history-search mu-br-search-field">
                <span class="mu-br-search-icon" aria-hidden="true">
                    <Icon name=IconName::Search class="af-icon--sm" />
                </span>
                <input
                    type="search"
                    class="mu-search-input mu-br-search-input"
                    placeholder="Filter history"
                    aria-label="Filter listening history"
                    prop:value=move || draft_query.get()
                    on:input=move |ev| {
                        draft_query.set(event_target_value(&ev));
                        spawn_local(async move {
                            let typed = draft_query.get_untracked();
                            TimeoutFuture::new(220).await;
                            if draft_query.try_get_untracked().as_ref() == Some(&typed) {
                                controller.load(typed);
                            }
                        });
                    }
                />
                <Show when=move || !controller.query.with(|q| q.trim().is_empty())>
                    <button
                        type="button"
                        class="af-v2-btn"
                        data-variant="ghost"
                        on:click=move |_| {
                            draft_query.set(String::new());
                            controller.load(String::new());
                        }
                    >
                        "Clear"
                    </button>
                </Show>
            </div>

            {move || controller.action_error.get().map(|err| view! {
                <PersonalErrorBanner err=err />
            })}

            {move || match controller.state.get() {
                HistoryState::Loading => view! {
                    <MusicLoading kind=MusicLoadingKind::Listed />
                }.into_any(),
                HistoryState::Empty { filtered } => {
                    if filtered {
                        view! {
                            <MusicEmptyState
                                icon=IconName::Search
                                title="No matching plays"
                                hint="Try a different song, artist, or album name."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    data-tone="accent"
                                    on:click=move |_| {
                                        draft_query.set(String::new());
                                        controller.load(String::new());
                                    }
                                >
                                    "Clear Filter"
                                </button>
                            </MusicEmptyState>
                        }.into_any()
                    } else {
                        view! {
                            <MusicEmptyState
                                icon=IconName::History
                                title="Your listening history is empty"
                                hint="Songs you play show up here, day by day."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    data-tone="accent"
                                    on:click=move |_| app.navigate("/music")
                                >
                                    "Browse Music"
                                </button>
                            </MusicEmptyState>
                        }.into_any()
                    }
                }
                HistoryState::Error(err) => view! {
                    <LibraryLoadFailed
                        what="your listening history"
                        err=err.message
                        on_retry=Callback::new(move |()| {
                            controller.load(controller.query.get_untracked())
                        })
                    />
                }.into_any(),
                HistoryState::Ready { items, next_cursor } => {
                    let tz = browser_tz_offset_min();
                    let today = today_local_date(tz);
                    let groups = group_history_by_day(&items, tz, today);
                    let all_tracks: Vec<MusicTrack> =
                        items.iter().map(|e| e.track.clone()).collect();
                    let entry_refs = StoredValue::new(
                        items
                            .iter()
                            .map(|e| (e.id, e.track.track_ref.clone()))
                            .collect::<Vec<_>>(),
                    );
                    let newest_active_entry_id = Memo::new(move |_| {
                        let cur_ref = music.and_then(|m| {
                            m.queue.with(|q| {
                                q.current
                                    .and_then(|c| q.items.get(c as usize))
                                    .map(|e| e.track.track_ref.clone())
                            })
                        })?;
                        entry_refs.with_value(|list| {
                            list.iter()
                                .find(|(_, tref)| tref == &cur_ref)
                                .map(|(id, _)| *id)
                        })
                    });
                    let has_more = next_cursor.is_some();

                    struct IndexedHistoryGroup {
                        date_key: String,
                        label: String,
                        entries: Vec<(usize, MusicPlayHistoryEntry)>,
                    }

                    // Track flat index across day groups so clicking any row queues the whole list cleanly.
                    let mut running_idx = 0usize;
                    let indexed_groups: Vec<IndexedHistoryGroup> = groups
                        .into_iter()
                        .map(|g| {
                            let entries: Vec<(usize, MusicPlayHistoryEntry)> = g
                                .entries
                                .into_iter()
                                .map(|e| {
                                    let idx = running_idx;
                                    running_idx += 1;
                                    (idx, e)
                                })
                                .collect();
                            IndexedHistoryGroup {
                                date_key: g.date_key,
                                label: g.label,
                                entries,
                            }
                        })
                        .collect();

                    view! {
                        <div class="mu-p-history-body">
                            {indexed_groups
                                .into_iter()
                                .map(|group| {
                                    let IndexedHistoryGroup {
                                        date_key,
                                        label,
                                        entries,
                                    } = group;
                                    let day_count = entries.len();
                                    let count_txt = count_label(day_count as u64, "play", "plays");
                                    view! {
                                        <section class="mu-p-day-group" data-day=date_key>
                                            <header class="mu-p-day-head">
                                                <h2 class="mu-p-day-title">{label}</h2>
                                                <span class="mu-p-day-count">{count_txt}</span>
                                            </header>
                                            <div class="mu-pl-list mu-p-history-list">
                                                {entries
                                                    .into_iter()
                                                    .map(|(flat_idx, entry)| {
                                                        let entry_id = entry.id;
                                                        let time_label = parse_rfc3339_to_unix_secs(&entry.played_at)
                                                            .map(|s| format_local_time_12h(unix_secs_to_local(s, tz)))
                                                            .unwrap_or_default();
                                                        let track = entry.track;
                                                        let mk = format!("hist:{entry_id}");
                                                        let unavailable = track.state.unavailable;
                                                        let explicit = track.explicit;
                                                        let title = track.title.clone();
                                                        let title_aria = title.clone();
                                                        let art = track.art.clone();
                                                        let artists = track.artists.clone();
                                                        let album = track.album.clone();
                                                        let duration_label = track
                                                            .duration_ms
                                                            .map(format_duration_ms)
                                                            .unwrap_or_default();
                                                        let fav_sig = RwSignal::new(track.state.favorite);
                                                        let fav_tref = track.track_ref.clone();
                                                        let fav_label = track.title.clone();
                                                        let menu_track = track.clone();
                                                        let play_list = StoredValue::new(all_tracks.clone());

                                                        let is_active_entry = Memo::new(move |_| {
                                                            newest_active_entry_id.get() == Some(entry_id)
                                                        });
                                                        let is_playing_here = Memo::new(move |_| {
                                                            is_active_entry.get()
                                                                && music.is_some_and(|m| m.playing.get())
                                                        });

                                                        let play_row = move || {
                                                            if unavailable {
                                                                app.show_toast("warn", "This song is currently unavailable.");
                                                                return;
                                                            }
                                                            if let Some(m) = music {
                                                                if is_active_entry.get_untracked() {
                                                                    m.toggle();
                                                                } else {
                                                                    m.play_now(play_list.get_value(), flat_idx, "history");
                                                                }
                                                            }
                                                        };

                                                        view! {
                                                            <div
                                                                class=move || {
                                                                    let mut cls = String::from("mu-pl-row mu-p-history-row");
                                                                    if is_active_entry.get() {
                                                                        cls.push_str(" mu-track-row--active");
                                                                    }
                                                                    if unavailable {
                                                                        cls.push_str(" mu-track-row--unavailable");
                                                                    }
                                                                    cls
                                                                }
                                                            >
                                                                <button
                                                                    type="button"
                                                                    class="mu-track-play"
                                                                    disabled=unavailable
                                                                    aria-label=move || {
                                                                        if is_playing_here.get() {
                                                                            format!("Pause {title_aria}")
                                                                        } else {
                                                                            format!("Play {title_aria}")
                                                                        }
                                                                    }
                                                                    on:click=move |_| play_row()
                                                                >
                                                                    <span class="mu-track-art-wrap">
                                                                        <MusicArtwork
                                                                            art=art.clone()
                                                                            alt=title.clone()
                                                                            size=40
                                                                            thumb=true
                                                                        />
                                                                        <span class="mu-track-play-badge" aria-hidden="true">
                                                                            {move || is_active_entry.get().then(|| view! {
                                                                                <NowPlayingBars playing=is_playing_here />
                                                                            })}
                                                                            {move || {
                                                                                let name = if is_playing_here.get() { IconName::Pause } else { IconName::Play };
                                                                                view! { <Icon name=name class="af-icon--sm" /> }
                                                                            }}
                                                                        </span>
                                                                    </span>
                                                                </button>

                                                                <div class="mu-track-main mu-pl-track-main">
                                                                    <div class="mu-track-title-line">
                                                                        <button
                                                                            type="button"
                                                                            class="mu-track-title-btn"
                                                                            disabled=unavailable
                                                                            on:click=move |_| play_row()
                                                                        >
                                                                            <span class="mu-track-title">{title}</span>
                                                                        </button>
                                                                        {explicit.then(|| view! { <ExplicitBadge /> })}
                                                                    </div>
                                                                    <div class="mu-track-artists">
                                                                        <span class="mu-artist-line">
                                                                            {if artists.is_empty() {
                                                                                view! { <span class="mu-track-artist-plain">"Unknown Artist"</span> }.into_any()
                                                                            } else {
                                                                                let count = artists.len();
                                                                                artists
                                                                                    .into_iter()
                                                                                    .enumerate()
                                                                                    .map(|(i, artist)| {
                                                                                        let sep = (i + 1 < count).then_some(", ");
                                                                                        match artist.id {
                                                                                            Some(aid) => {
                                                                                                let href = format!("/music/artist/{}", encode_uri_component(&aid));
                                                                                                let follow = go(app, href.clone());
                                                                                                view! {
                                                                                                    <span class="mu-artist-link-wrap">
                                                                                                        <a
                                                                                                            class="mu-inline-link"
                                                                                                            href=href
                                                                                                            on:click=move |ev| {
                                                                                                                ev.stop_propagation();
                                                                                                                follow(ev);
                                                                                                            }
                                                                                                        >
                                                                                                            {artist.name}
                                                                                                        </a>
                                                                                                        {sep}
                                                                                                    </span>
                                                                                                }.into_any()
                                                                                            }
                                                                                            None => view! {
                                                                                                <span class="mu-track-artist-plain">
                                                                                                    {artist.name}{sep}
                                                                                                </span>
                                                                                            }.into_any(),
                                                                                        }
                                                                                    })
                                                                                    .collect_view()
                                                                                    .into_any()
                                                                            }}
                                                                        </span>
                                                                        {unavailable.then(|| view! {
                                                                            <span class="mu-track-unavailable">"Unavailable"</span>
                                                                        })}
                                                                        {(!time_label.is_empty()).then(|| view! {
                                                                            <span class="mu-p-history-mobile-time">
                                                                                {format!("· {time_label}")}
                                                                            </span>
                                                                        })}
                                                                    </div>
                                                                </div>

                                                                <div class="mu-track-album">
                                                                    {match album {
                                                                        Some(alb) => match alb.id {
                                                                            Some(aid) => {
                                                                                let href = format!("/music/album/{}", encode_uri_component(&aid));
                                                                                let follow = go(app, href.clone());
                                                                                view! {
                                                                                    <a
                                                                                        class="mu-inline-link mu-track-album-link"
                                                                                        href=href
                                                                                        on:click=move |ev| {
                                                                                            ev.stop_propagation();
                                                                                            follow(ev);
                                                                                        }
                                                                                    >
                                                                                        {alb.name}
                                                                                    </a>
                                                                                }.into_any()
                                                                            }
                                                                            None => view! { <span class="mu-track-album-text">{alb.name}</span> }.into_any(),
                                                                        },
                                                                        None => view! { <span class="mu-track-album-text">""</span> }.into_any(),
                                                                    }}
                                                                </div>

                                                                <span class="mu-p-history-time">{time_label}</span>

                                                                <div class="mu-track-actions">
                                                                    <FavoriteButton
                                                                        favorite=Signal::derive(move || fav_sig.get())
                                                                        label=fav_label
                                                                        compact=true
                                                                        on_toggle=Callback::new(move |next_fav| {
                                                                            let url = format!(
                                                                                "/api/hub/music/tracks/{}/favorite",
                                                                                encode_uri_component(&fav_tref)
                                                                            );
                                                                            spawn_local(async move {
                                                                                match api_put::<MusicTrackFavoriteRequest, serde_json::Value>(
                                                                                    &url,
                                                                                    &MusicTrackFavoriteRequest { favorite: next_fav },
                                                                                )
                                                                                .await
                                                                                {
                                                                                    Ok(_) => {
                                                                                        let _ = fav_sig.try_set(next_fav);
                                                                                    }
                                                                                    Err(err) => app.show_toast("bad", &err.message),
                                                                                }
                                                                            });
                                                                        })
                                                                    />
                                                                    <span class="mu-track-duration">{duration_label}</span>
                                                                    <TrackMenu
                                                                        track=menu_track
                                                                        menu_key=mk
                                                                        on_remove=(
                                                                            "Remove from History",
                                                                            Callback::new(move |_| controller.delete_one(entry_id)),
                                                                        )
                                                                    />
                                                                </div>
                                                            </div>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </div>
                                        </section>
                                    }
                                })
                                .collect_view()}

                            <Show when=move || has_more>
                                <div class="mu-load-more-wrap">
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        disabled=move || controller.loading_more.get()
                                        on:click=move |_| controller.load_more()
                                    >
                                        {move || if controller.loading_more.get() { "Loading…" } else { "Load Older Plays" }}
                                    </button>
                                </div>
                            </Show>
                        </div>
                    }.into_any()
                }
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::MusicTrack;

    fn entry(id: i64, played_at: &str) -> MusicPlayHistoryEntry {
        MusicPlayHistoryEntry {
            id,
            track: MusicTrack {
                track_ref: format!("trk_{id}"),
                title: format!("Track {id}"),
                ..Default::default()
            },
            played_at: played_at.to_string(),
            ms_played: 180_000,
            completed: true,
            source_kind: None,
            source_id: None,
        }
    }

    #[test]
    fn rfc3339_parser_and_timezone_conversion_handle_year_month_and_leap_boundaries() {
        // 2026-12-31T23:30:00Z -> UTC is 2026-12-31 23:30, Tokyo (+540) is 2027-01-01 08:30!
        let secs = parse_rfc3339_to_unix_secs("2026-12-31T23:30:00.123Z").unwrap();
        let utc = unix_secs_to_local(secs, 0);
        assert_eq!(
            utc,
            LocalDateTime {
                date: CivilDate {
                    year: 2026,
                    month: 12,
                    day: 31
                },
                hour: 23,
                minute: 30,
            }
        );
        let tokyo = unix_secs_to_local(secs, 540);
        assert_eq!(
            tokyo,
            LocalDateTime {
                date: CivilDate {
                    year: 2027,
                    month: 1,
                    day: 1
                },
                hour: 8,
                minute: 30,
            }
        );
        assert_eq!(format_local_time_12h(tokyo), "8:30 AM");

        // 2026-01-01T02:15:00Z -> New York (-300) is 2025-12-31 21:15 (9:15 PM)!
        let jan1 = parse_rfc3339_to_unix_secs("2026-01-01T02:15:00Z").unwrap();
        let ny = unix_secs_to_local(jan1, -300);
        assert_eq!(
            ny.date,
            CivilDate {
                year: 2025,
                month: 12,
                day: 31
            }
        );
        assert_eq!(format_local_time_12h(ny), "9:15 PM");

        // Half-hour timezone (India UTC+05:30 = +330) & explicit stored offset (+02:00)
        let with_offset = parse_rfc3339_to_unix_secs("2024-02-29T23:45:00+02:00").unwrap();
        let india = unix_secs_to_local(with_offset, 330);
        assert_eq!(
            india.date,
            CivilDate {
                year: 2024,
                month: 3,
                day: 1
            }
        );
        assert_eq!(india.hour, 3);
        assert_eq!(india.minute, 15);

        // Rejects invalid leap day & malformed inputs
        assert!(parse_rfc3339_to_unix_secs("2025-02-29T12:00:00Z").is_none());
        assert!(parse_rfc3339_to_unix_secs("2026-13-01T00:00:00Z").is_none());
        assert!(parse_rfc3339_to_unix_secs("not-a-timestamp").is_none());
    }

    #[test]
    fn group_history_by_day_respects_user_timezone_and_relative_headings() {
        let entries = vec![
            entry(1, "2026-12-31T23:30:00Z"), // Tokyo: 2027-01-01 ("Today"); UTC: 2026-12-31 ("Yesterday")
            entry(2, "2026-12-31T14:00:00Z"), // Tokyo: 2026-12-31 ("Yesterday"); UTC: 2026-12-31 ("Yesterday")
            entry(3, "2026-12-20T10:00:00Z"), // Tokyo: 2026-12-20 ("December 20, 2026" relative to 2027-01-01)
            entry(4, "corrupt-ts"),           // Fallback "Earlier"
        ];

        // Viewed from Tokyo (UTC+9) on 2027-01-01:
        let today_tokyo = CivilDate {
            year: 2027,
            month: 1,
            day: 1,
        };
        let groups_tokyo = group_history_by_day(&entries, 540, today_tokyo);
        assert_eq!(groups_tokyo.len(), 4);
        assert_eq!(groups_tokyo[0].date_key, "2027-01-01");
        assert_eq!(groups_tokyo[0].label, "Today");
        assert_eq!(groups_tokyo[0].entries.len(), 1);
        assert_eq!(groups_tokyo[1].date_key, "2026-12-31");
        assert_eq!(groups_tokyo[1].label, "Yesterday");
        assert_eq!(groups_tokyo[2].date_key, "2026-12-20");
        assert_eq!(groups_tokyo[2].label, "December 20, 2026");
        assert_eq!(groups_tokyo[3].label, "Earlier");

        // Viewed from UTC (0) on 2026-12-31: entries 1 and 2 collapse into ONE "Today" group!
        let today_utc = CivilDate {
            year: 2026,
            month: 12,
            day: 31,
        };
        let groups_utc = group_history_by_day(&entries, 0, today_utc);
        assert_eq!(groups_utc.len(), 3);
        assert_eq!(groups_utc[0].date_key, "2026-12-31");
        assert_eq!(groups_utc[0].label, "Today");
        assert_eq!(groups_utc[0].entries.len(), 2);
        assert_eq!(groups_utc[1].label, "December 20");
    }

    #[test]
    fn history_url_builder_and_single_delete_helper_work_cleanly() {
        assert_eq!(
            build_history_url(None, 50, ""),
            "/api/hub/music/history?limit=50"
        );
        assert_eq!(
            build_history_url(Some("cur_1"), 500, "  synth garden "),
            "/api/hub/music/history?limit=100&cursor=cur_1&q=synth%20garden"
        );

        let mut list = vec![
            entry(10, "2026-12-22T10:00:00Z"),
            entry(11, "2026-12-22T09:00:00Z"),
        ];
        assert!(remove_history_entry_in_place(&mut list, 10));
        assert!(!remove_history_entry_in_place(&mut list, 999));
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, 11);
    }
}
