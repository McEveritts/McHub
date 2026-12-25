//! `/music/replay` Monthly and yearly Listening Replay page with flat horizontal charts,
//! big tabular numbers, milestones, streaks, timezone-offset propagation, and share-to-Chat.

use std::sync::Arc;

use leptos::prelude::*;
use mchub_models::{MediaKind, MediaRef, MusicReplay, MusicReplayMilestone, MusicTrack};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    clean_display_name, copy_to_clipboard, encode_uri_component, get_json_cancellable,
    RequestCanceler,
};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    AlbumCard, MusicArtwork, MusicArtworkShape, MusicBackLink, MusicEmptyState, TrackRow,
};
use crate::music::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicPageHeader, MusicSectionHead};
use crate::pages::music::for_you::{classify_api_error, PersonalError};
use crate::pages::music::library::{count_label, LibraryLoadFailed};

/// Minimum & maximum valid UTC timezone offset in minutes east of UTC (matches server contract).
pub const MIN_TZ_OFFSET_MIN: i32 = -12 * 60;
pub const MAX_TZ_OFFSET_MIN: i32 = 14 * 60;

/// Maximum plain-text length for a Replay summary shared to Chat.
pub const REPLAY_SHARE_MAX_CHARS: usize = 1_800;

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

const SHORT_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Returns the browser's signed UTC offset in minutes EAST of UTC (matching `GET /replay?tz_offset_min=`),
/// e.g. `-300` for UTC-05:00 and `+540` for UTC+09:00.
pub fn browser_tz_offset_min() -> i32 {
    #[cfg(target_arch = "wasm32")]
    {
        // JS `getTimezoneOffset()` returns minutes WEST of UTC, so negate to get east-of-UTC.
        let west_min = js_sys::Date::new_0().get_timezone_offset();
        if west_min.is_finite() {
            let east = -(west_min.round() as i32);
            return clamp_tz_offset_min(east);
        }
        0
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        0
    }
}

/// Clamps a timezone offset in minutes to valid ISO-8601 bounds (`-720..=840`).
pub fn clamp_tz_offset_min(offset_min: i32) -> i32 {
    offset_min.clamp(MIN_TZ_OFFSET_MIN, MAX_TZ_OFFSET_MIN)
}

/// Builds the `/api/hub/music/replay` URL with explicit timezone offset and optional period.
pub fn build_replay_url(period: Option<&str>, tz_offset_min: i32) -> String {
    let tz = clamp_tz_offset_min(tz_offset_min);
    match period.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!(
            "/api/hub/music/replay?period={}&tz_offset_min={tz}",
            encode_uri_component(p)
        ),
        None => format!("/api/hub/music/replay?tz_offset_min={tz}"),
    }
}

/// Builds the canonical SPA route `/music/replay[?period=...]`.
pub fn build_replay_route(period: Option<&str>) -> String {
    match period.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("/music/replay?period={}", encode_uri_component(p)),
        None => "/music/replay".to_string(),
    }
}

/// True when `period` is a `YYYY-MM` monthly period string.
pub fn is_monthly_period(period: &str) -> bool {
    let s = period.trim();
    s.len() == 7
        && s.as_bytes()[4] == b'-'
        && s[..4].bytes().all(|b| b.is_ascii_digit())
        && s[5..7].parse::<u32>().is_ok_and(|m| (1..=12).contains(&m))
}

/// True when `period` is a `YYYY` yearly period string.
pub fn is_yearly_period(period: &str) -> bool {
    let s = period.trim();
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Formats `"2026"` -> `"2026"` and `"2026-12"` -> `"December 2026"`.
pub fn format_period_label(period: &str) -> String {
    let s = period.trim();
    if is_monthly_period(s) {
        if let Ok(month) = s[5..7].parse::<usize>() {
            if let Some(name) = FULL_MONTHS.get(month.saturating_sub(1)) {
                return format!("{name} {}", &s[..4]);
            }
        }
    }
    if s.is_empty() {
        "This Year".to_string()
    } else {
        s.to_string()
    }
}

/// True when `months` contains valid `YYYY-MM` entries from more than one calendar year.
pub fn months_span_multiple_years(months: &[String]) -> bool {
    let mut first_year: Option<&str> = None;
    for m in months {
        let s = m.trim();
        if !is_monthly_period(s) {
            continue;
        }
        let year = &s[..4];
        match first_year {
            None => first_year = Some(year),
            Some(y) if y != year => return true,
            Some(_) => {}
        }
    }
    false
}

/// Formats a monthly period pill concisely (`"2026-12"` -> `"Dec"`, or `"Dec '26"` when pills
/// span multiple years). Falls back to [`format_period_label`] for non-monthly inputs.
pub fn format_short_month_label(period: &str, multi_year: bool) -> String {
    let s = period.trim();
    if is_monthly_period(s) {
        if let Ok(month) = s[5..7].parse::<usize>() {
            if let Some(short) = SHORT_MONTHS.get(month.saturating_sub(1)) {
                return if multi_year {
                    format!("{short} '{}", &s[2..4])
                } else {
                    (*short).to_string()
                };
            }
        }
    }
    format_period_label(s)
}

/// Splits `available_periods` into `(years, months)`, preserving server descending order.
pub fn split_available_periods(periods: &[String]) -> (Vec<String>, Vec<String>) {
    let mut years = Vec::new();
    let mut months = Vec::new();
    for p in periods {
        if is_monthly_period(p) {
            months.push(p.clone());
        } else if is_yearly_period(p) {
            years.push(p.clone());
        }
    }
    (years, months)
}

/// Filters `months` to only those belonging to the chosen calendar year (`active_period`'s year,
/// or the first available year when `active_period` is empty).
pub fn filter_months_for_year(
    months: &[String],
    active_period: &str,
    years: &[String],
) -> Vec<String> {
    let active = active_period.trim();
    let chosen_year = if is_yearly_period(active) || is_monthly_period(active) {
        Some(&active[..4])
    } else {
        years
            .first()
            .map(String::as_str)
            .filter(|y| is_yearly_period(y))
            .or_else(|| {
                months
                    .iter()
                    .map(String::as_str)
                    .find(|m| is_monthly_period(m))
                    .map(|m| &m[..4])
            })
    };
    let Some(year) = chosen_year else {
        return months.to_vec();
    };
    let prefix = format!("{year}-");
    let filtered: Vec<String> = months
        .iter()
        .filter(|m| m.trim().starts_with(&prefix))
        .cloned()
        .collect();
    if filtered.is_empty() {
        months.to_vec()
    } else {
        filtered
    }
}

/// Formats an integer with ASCII thousands separators (`1234567` -> `"1,234,567"`).
pub fn format_number_with_commas(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats Replay listening minutes cleanly (`"0 min"`, `"45 min"`, `"1 hr"`, `"2 hr 15 min"`).
pub fn format_listening_time(minutes: u64) -> String {
    if minutes < 60 {
        return format!("{} min", format_number_with_commas(minutes));
    }
    let hrs = minutes / 60;
    let rem = minutes % 60;
    if rem == 0 {
        format!("{} hr", format_number_with_commas(hrs))
    } else {
        format!("{} hr {rem} min", format_number_with_commas(hrs))
    }
}

/// Computes an integer percentage `0..=100` for flat horizontal bar charts,
/// clamping non-zero values to at least `4%` so small bars stay legible.
pub fn compute_bar_width_pct(value: u64, max_value: u64) -> u8 {
    if value == 0 || max_value == 0 {
        return 0;
    }
    if value >= max_value {
        return 100;
    }
    let raw = ((value.saturating_mul(100)) + (max_value / 2)) / max_value;
    (raw as u8).clamp(4, 100)
}

/// True when the server reported insufficient listening data for the period.
pub fn is_not_enough_data(replay: &MusicReplay) -> bool {
    replay.plays == 0 || replay.milestones.iter().any(|m| m.id == "not_enough_data")
}

/// Extracts the server's `not_enough_data` explanation or produces a clear default.
pub fn not_enough_data_detail(replay: &MusicReplay) -> String {
    if let Some(ms) = replay.milestones.iter().find(|m| m.id == "not_enough_data") {
        if !ms.detail.trim().is_empty() {
            return ms.detail.clone();
        }
    }
    let label = format_period_label(&replay.period);
    if replay.plays == 0 {
        format!("No plays recorded for {label} yet. Start listening to build your Replay.")
    } else {
        format!("Keep listening in {label} to unlock full Replay milestones and streaks.")
    }
}

/// Separates Replay milestones into `(streaks, achievements)`, filtering out the
/// `not_enough_data` sentinel.
pub fn partition_milestones(
    milestones: &[MusicReplayMilestone],
) -> (Vec<MusicReplayMilestone>, Vec<MusicReplayMilestone>) {
    let mut streaks = Vec::new();
    let mut achievements = Vec::new();
    for m in milestones {
        if m.id == "not_enough_data" {
            continue;
        }
        if m.id.starts_with("streak_") {
            streaks.push(m.clone());
        } else {
            achievements.push(m.clone());
        }
    }
    (streaks, achievements)
}

/// Truncates a string safely on UTF-8 character boundaries with an ellipsis when needed.
fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let count = raw.chars().count();
    if count <= max_chars {
        return raw.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = raw.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Formats a clean plain-text Replay summary suitable for sharing to McHub Chat or clipboard.
pub fn format_replay_share_text(replay: &MusicReplay, display_name: Option<&str>) -> String {
    let period_label = format_period_label(&replay.period);
    let clean_name = display_name
        .map(clean_display_name)
        .filter(|s| !s.is_empty());

    let mut lines: Vec<String> = Vec::new();
    match clean_name {
        Some(name) => lines.push(format!("Music Replay · {period_label} ({name})")),
        None => lines.push(format!("Music Replay · {period_label}")),
    }

    if is_not_enough_data(replay) && replay.plays == 0 {
        lines.push(not_enough_data_detail(replay));
        return truncate_chars(&lines.join("\n"), REPLAY_SHARE_MAX_CHARS);
    }

    let plays_label = if replay.plays == 1 {
        "1 play".to_string()
    } else {
        format!("{} plays", format_number_with_commas(replay.plays))
    };
    lines.push(format!(
        "{plays_label} · {} listened",
        format_listening_time(replay.minutes)
    ));

    if !replay.songs.is_empty() {
        lines.push(String::new());
        lines.push("Top Songs:".to_string());
        for entry in replay.songs.iter().take(3) {
            let title = truncate_chars(&entry.item.title, 72);
            let artist = truncate_chars(&entry.item.artist_display(), 56);
            lines.push(format!(
                "{}. {} — {} ({} {})",
                entry.rank,
                title,
                artist,
                format_number_with_commas(entry.plays),
                if entry.plays == 1 { "play" } else { "plays" }
            ));
        }
    }

    if !replay.artists.is_empty() {
        lines.push(String::new());
        lines.push("Top Artists:".to_string());
        for entry in replay.artists.iter().take(3) {
            let name = truncate_chars(&entry.item.name, 64);
            lines.push(format!(
                "{}. {} ({} {})",
                entry.rank,
                name,
                format_number_with_commas(entry.plays),
                if entry.plays == 1 { "play" } else { "plays" }
            ));
        }
    }

    if let Some(top_album) = replay.albums.first() {
        let alb_title = truncate_chars(&top_album.item.title, 64);
        let alb_artist = top_album
            .item
            .artists
            .first()
            .map(|a| truncate_chars(&a.name, 48))
            .filter(|a| !a.is_empty());
        let alb_line = match alb_artist {
            Some(art) => format!(
                "Top Album: {alb_title} — {art} ({} {})",
                format_number_with_commas(top_album.plays),
                if top_album.plays == 1 {
                    "play"
                } else {
                    "plays"
                }
            ),
            None => format!(
                "Top Album: {alb_title} ({} {})",
                format_number_with_commas(top_album.plays),
                if top_album.plays == 1 {
                    "play"
                } else {
                    "plays"
                }
            ),
        };
        lines.push(String::new());
        lines.push(alb_line);
    }

    let (streaks, achievements) = partition_milestones(&replay.milestones);
    let highlights: Vec<String> = streaks
        .iter()
        .take(1)
        .chain(achievements.iter().take(2))
        .map(|m| truncate_chars(&m.title, 48))
        .collect();
    if !highlights.is_empty() {
        lines.push(format!("Highlights: {}", highlights.join(" · ")));
    }

    truncate_chars(&lines.join("\n"), REPLAY_SHARE_MAX_CHARS)
}

/// Builds the [`MediaRef`] paired with `prefill_body` when sharing Replay to Chat.
pub fn build_replay_chat_media_ref(replay: &MusicReplay) -> MediaRef {
    let label = format_period_label(&replay.period);
    let year = replay.period.get(..4).and_then(|y| y.parse::<u32>().ok());
    MediaRef {
        item_id: None,
        title: format!("Music Replay · {label}"),
        kind: MediaKind::Music,
        subtitle: Some(format!(
            "{} plays · {}",
            format_number_with_commas(replay.plays),
            format_listening_time(replay.minutes)
        )),
        year,
        tmdb_id: None,
    }
}

/// Lifecycle state for `/music/replay`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ReplayState {
    #[default]
    Loading,
    Ready(MusicReplay),
    NotEnoughData(MusicReplay),
    Error(PersonalError),
}

/// Classifies a fetched [`MusicReplay`] into `Ready` or `NotEnoughData`.
pub fn evaluate_replay_state(replay: MusicReplay) -> ReplayState {
    if is_not_enough_data(&replay) {
        ReplayState::NotEnoughData(replay)
    } else {
        ReplayState::Ready(replay)
    }
}

/// Reactive data loader and share controller for `/music/replay`.
#[derive(Clone, Copy)]
pub struct ReplayController {
    pub state: RwSignal<ReplayState>,
    pub selected_period: RwSignal<Option<String>>,
    pub copied: RwSignal<bool>,
    canceler: StoredValue<RequestCanceler, LocalStorage>,
}

impl ReplayController {
    pub fn new(initial_period: Option<String>) -> Self {
        Self {
            state: RwSignal::new(ReplayState::Loading),
            selected_period: RwSignal::new(initial_period),
            copied: RwSignal::new(false),
            canceler: StoredValue::new_local(RequestCanceler::new()),
        }
    }

    pub fn load(&self, period: Option<String>) {
        self.selected_period.set(period.clone());
        self.state.set(ReplayState::Loading);
        self.copied.set(false);
        let Some(canceler) = self.canceler.try_get_value() else {
            return;
        };
        let tz = browser_tz_offset_min();
        let url = build_replay_url(period.as_deref(), tz);
        let this = *self;
        spawn_local(async move {
            let outcome = get_json_cancellable::<MusicReplay>(&url, &canceler).await;
            let Some(res) = outcome else {
                return;
            };
            let next = match res {
                Ok(replay) => evaluate_replay_state(replay),
                Err(err) => ReplayState::Error(classify_api_error(&err)),
            };
            let _ = this.state.try_set(next);
        });
    }

    /// Opens McHub Chat with this Replay summary pre-filled as text.
    pub fn share_to_chat(&self) {
        let app = crate::app();
        let replay = self.state.with_untracked(|s| match s {
            ReplayState::Ready(r) | ReplayState::NotEnoughData(r) => Some(r.clone()),
            _ => None,
        });
        let Some(replay) = replay else { return };
        let display_name = app
            .session
            .with_untracked(|s| s.as_ref().map(|sess| sess.user.display_name.clone()));
        let text = format_replay_share_text(&replay, display_name.as_deref());
        let media_ref = build_replay_chat_media_ref(&replay);
        app.open_discuss_with_media_ref_and_body(media_ref, Some(text));
    }

    /// Copies the plain-text Replay summary to the clipboard.
    pub fn copy_share_text(&self) {
        let app = crate::app();
        let replay = self.state.with_untracked(|s| match s {
            ReplayState::Ready(r) | ReplayState::NotEnoughData(r) => Some(r.clone()),
            _ => None,
        });
        let Some(replay) = replay else { return };
        let display_name = app
            .session
            .with_untracked(|s| s.as_ref().map(|sess| sess.user.display_name.clone()));
        let text = format_replay_share_text(&replay, display_name.as_deref());
        let this = *self;
        spawn_local(async move {
            if copy_to_clipboard(&text).await {
                let _ = this.copied.try_set(true);
                app.show_toast("ok", "Replay summary copied.");
            } else {
                app.show_toast("warn", "Could not copy Replay summary.");
            }
        });
    }

    pub fn abort(&self) {
        if let Some(c) = self.canceler.try_get_value() {
            c.abort();
        }
    }
}

#[component]
fn ReplayPeriodBar(
    available_periods: Vec<String>,
    active_period: String,
    controller: ReplayController,
) -> impl IntoView {
    let app = crate::app();
    let (years, all_months) = split_available_periods(&available_periods);
    let months = filter_months_for_year(&all_months, &active_period, &years);
    if years.is_empty() && months.is_empty() {
        return view! { <span /> }.into_any();
    }
    let active_for_years = active_period.clone();
    let active_for_months = active_period;

    view! {
        <div class="mu-p-period-bar" role="group" aria-label="Replay period">
            {years
                .into_iter()
                .map(|per| {
                    let is_active = active_for_years == per || active_for_years.starts_with(&format!("{per}-"));
                    let is_shown = active_for_years == per;
                    let p_click = per.clone();
                    view! {
                        <button
                            type="button"
                            class="af-v2-btn"
                            data-variant=(!is_active).then_some("ghost")
                            data-tone=is_shown.then_some("accent")
                            aria-pressed=is_shown.to_string()
                            on:click=move |_| {
                                app.navigate(&build_replay_route(Some(&p_click)));
                                controller.load(Some(p_click.clone()));
                            }
                        >
                            {per}
                        </button>
                    }
                })
                .collect_view()}

            {(!months.is_empty()).then(|| {
                let multi_year = months_span_multiple_years(&months);
                let months_select = months.clone();
                let on_month = months.contains(&active_for_months);
                let active_select = active_for_months.clone();
                view! {
                    <select
                        class="af-v2-select mu-p-period-select"
                        data-active=on_month.to_string()
                        aria-label="Month"
                        on:change=move |ev| {
                            let per = event_target_value(&ev);
                            if !per.is_empty() {
                                app.navigate(&build_replay_route(Some(&per)));
                                controller.load(Some(per));
                            }
                        }
                    >
                        <option value="" selected=!on_month disabled=true>"Month"</option>
                        {months_select
                            .into_iter()
                            .map(|per| {
                                let chosen = per == active_select;
                                let label = format_period_label(&per);
                                view! { <option value=per selected=chosen>{label}</option> }
                            })
                            .collect_view()}
                    </select>
                    <div class="mu-p-period-months">
                        {months
                            .into_iter()
                            .map(|per| {
                                let is_active = per == active_for_months;
                                let short_label = format_short_month_label(&per, multi_year);
                                let full_label = format_period_label(&per);
                                let p_click = per.clone();
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        data-variant=(!is_active).then_some("ghost")
                                        data-tone=is_active.then_some("accent")
                                        aria-pressed=is_active.to_string()
                                        aria-label=full_label.clone()
                                        title=full_label
                                        on:click=move |_| {
                                            app.navigate(&build_replay_route(Some(&p_click)));
                                            controller.load(Some(p_click.clone()));
                                        }
                                    >
                                        {short_label}
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>
                }
            })}
        </div>
    }
    .into_any()
}

/// Songs and artists stand side by side with this many rows each until "Show All" is pressed.
const REPLAY_SHORT: usize = 10;

#[component]
fn ReplayMore(all: RwSignal<bool>) -> impl IntoView {
    view! {
        <button
            type="button"
            class="af-v2-btn af-v2-btn--sm mu-p-replay-more"
            data-variant="ghost"
            aria-expanded=move || all.get().to_string()
            on:click=move |_| all.update(|a| *a = !*a)
        >
            <span>{move || if all.get() { "Show Less" } else { "Show All" }}</span>
            <Icon name=IconName::ChevronDown class="af-icon--sm mu-p-replay-chevron" />
        </button>
    }
}

#[component]
fn ReplayBody(replay: MusicReplay, controller: ReplayController, sparse: bool) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let period_label = format_period_label(&replay.period);
    let period_key = replay.period.clone();
    let detail_msg = sparse.then(|| not_enough_data_detail(&replay));

    let (streaks, achievements) = partition_milestones(&replay.milestones);
    let max_artist_plays = replay.artists.iter().map(|a| a.plays).max().unwrap_or(0);

    let top_artist_name = replay
        .artists
        .first()
        .map(|a| a.item.name.clone())
        .unwrap_or_else(|| "None yet".to_string());
    let top_artist_sub = replay
        .artists
        .first()
        .map(|a| {
            format!(
                "{} {}",
                format_number_with_commas(a.plays),
                if a.plays == 1 { "play" } else { "plays" }
            )
        })
        .unwrap_or_else(|| "Listen more to unlock".to_string());

    let top_artist_art = replay
        .artists
        .first()
        .map(|a| (a.item.art.clone(), a.item.name.clone()));
    let top_song_art = replay
        .songs
        .first()
        .map(|s| (s.item.art.clone(), s.item.title.clone()));

    let top_song_title = replay
        .songs
        .first()
        .map(|s| s.item.title.clone())
        .unwrap_or_else(|| "None yet".to_string());
    let top_song_artist = replay.songs.first().map(|s| s.item.artist_display());
    let top_song_plays = replay
        .songs
        .first()
        .map(|s| {
            format!(
                "{} {}",
                format_number_with_commas(s.plays),
                if s.plays == 1 { "play" } else { "plays" }
            )
        })
        .unwrap_or_else(|| "Listen more to unlock".to_string());

    let top_tracks: Vec<MusicTrack> = replay.songs.iter().map(|s| s.item.clone()).collect();
    let play_top_tracks = top_tracks.clone();
    let top_tracks = Arc::new(top_tracks);
    let play_period_src = format!("replay:{period_key}");
    let show_share = replay.plays > 0;
    let has_plays = replay.plays > 0;
    let songs_len = replay.songs.len();
    let artists_len = replay.artists.len();
    let all_songs = RwSignal::new(false);
    let all_artists = RwSignal::new(false);

    view! {
        <>
            <MusicPageHeader
                title=format!("Replay · {period_label}")
                facts=Signal::stored(if has_plays { detail_msg.clone().unwrap_or_default() } else { String::new() })
            >
                {show_share.then(|| view! {
                    <div class="mu-lib-head-actions">
                        <button
                            type="button"
                            class="af-v2-btn-primary"
                            on:click=move |_| controller.share_to_chat()
                        >
                            <Icon name=IconName::Share2 class="af-icon--sm" />
                            <span>"Share to Chat"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn"
                            on:click=move |_| controller.copy_share_text()
                        >
                            {move || if controller.copied.get() {
                                view! {
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                    <span>"Copied"</span>
                                }.into_any()
                            } else {
                                view! {
                                    <Icon name=IconName::Copy class="af-icon--sm" />
                                    <span>"Copy Summary"</span>
                                }.into_any()
                            }}
                        </button>
                    </div>
                })}
            </MusicPageHeader>

            <ReplayPeriodBar
                available_periods=replay.available_periods
                active_period=replay.period
                controller=controller
            />

            {(!has_plays).then(|| view! {
                <MusicEmptyState
                    icon=IconName::BarChart2
                    title=format!("No plays in {period_label}")
                    hint=detail_msg
                        .clone()
                        .unwrap_or_else(|| "Play some songs and your Replay fills up.".to_string())
                >
                    <button
                        type="button"
                        class="af-v2-btn"
                        on:click=move |_| app.navigate("/music")
                    >
                        "Browse Music"
                    </button>
                </MusicEmptyState>
            })}

            {has_plays.then(|| view! {
                <>
                    <div class="mu-p-kpi-grid">
                        <div class="mu-p-kpi-card">
                            <span class="mu-kpi-label">"Listening Time"</span>
                            <span class="mu-p-kpi-big">{format_listening_time(replay.minutes)}</span>
                            <span class="mu-p-kpi-sub">{format!("in {period_label}")}</span>
                        </div>
                        <div class="mu-p-kpi-card">
                            <span class="mu-kpi-label">"Total Plays"</span>
                            <span class="mu-p-kpi-big">{format_number_with_commas(replay.plays)}</span>
                            <span class="mu-p-kpi-sub">{format!("in {period_label}")}</span>
                        </div>
                        <div class="mu-p-kpi-card">
                            <span class="mu-kpi-label">"Top Artist"</span>
                            <span class="mu-p-kpi-text">{top_artist_name}</span>
                            <span class="mu-p-kpi-sub">{top_artist_sub}</span>
                            {top_artist_art.map(|(art, name)| view! {
                                <MusicArtwork art=art alt=name size=64 shape=MusicArtworkShape::Circle />
                            })}
                        </div>
                        <div class="mu-p-kpi-card">
                            <span class="mu-kpi-label">"Top Song"</span>
                            <span class="mu-p-kpi-text">{top_song_title}</span>
                            {match top_song_artist {
                                Some(artist) => view! {
                                    <span class="mu-p-kpi-sub mu-p-kpi-pair">
                                        <span>{artist}</span>
                                        <span>{top_song_plays}</span>
                                    </span>
                                }.into_any(),
                                None => view! {
                                    <span class="mu-p-kpi-sub">{top_song_plays}</span>
                                }.into_any(),
                            }}
                            {top_song_art.map(|(art, name)| view! {
                                <MusicArtwork art=art alt=name size=64 />
                            })}
                        </div>
                    </div>

                    <div class="mu-p-replay-cols">
                    {(!replay.songs.is_empty()).then(|| {
                        let play_list = play_top_tracks.clone();
                        let play_src = play_period_src.clone();
                        let shuffle_list = play_list.clone();
                        let shuffle_src = play_src.clone();
                        view! {
                            <section class="mu-shelf" aria-label="Top songs">
                                <MusicSectionHead title="Top Songs">
                                    {(songs_len > REPLAY_SHORT).then(|| view! { <ReplayMore all=all_songs /> })}
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm mu-br-shelf-song-action"
                                        data-variant="ghost"
                                        aria-label="Play Top Songs"
                                        on:click=move |_| {
                                            if let Some(m) = music {
                                                m.play_now(play_list.clone(), 0, play_src.clone());
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Play class="af-icon--sm" />
                                        <span>"Play"</span>
                                    </button>
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm mu-br-shelf-song-action"
                                        data-variant="ghost"
                                        aria-label="Shuffle Top Songs"
                                        on:click=move |_| {
                                            if let Some(m) = music {
                                                m.shuffle_play(shuffle_list.clone(), shuffle_src.clone());
                                            }
                                        }
                                    >
                                        <Icon name=IconName::Shuffle class="af-icon--sm" />
                                        <span>"Shuffle"</span>
                                    </button>
                                </MusicSectionHead>
                                <div
                                    class="mu-track-list mu-p-song-chart"
                                    class=("mu-p-chart-short", move || !all_songs.get())
                                >
                                    {replay
                                        .songs
                                        .into_iter()
                                        .enumerate()
                                        .map(|(i, entry)| {
                                            let mk = format!("replay:{period_key}:{}:{i}", entry.item.track_ref);
                                            let plays_txt = count_label(entry.plays, "play", "plays");
                                            let time_txt = format_listening_time(entry.minutes);
                                            view! {
                                                <div class="mu-p-song-chart-item">
                                                    <span class="mu-p-rank-num">{entry.rank}</span>
                                                    <div class="mu-p-song-chart-track">
                                                        <TrackRow
                                                            track=entry.item
                                                            show_art=true
                                                            show_album=false
                                                            queue_tracks=top_tracks.clone()
                                                            queue_index=i
                                                            queue_source=play_period_src.clone()
                                                            menu_key=mk
                                                            stat=(plays_txt, time_txt)
                                                        />
                                                    </div>
                                                </div>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            </section>
                        }
                    })}

                    {(!replay.artists.is_empty()).then(|| view! {
                        <section class="mu-shelf" aria-label="Top artists">
                            <MusicSectionHead title="Top Artists">
                                {(artists_len > REPLAY_SHORT).then(|| view! { <ReplayMore all=all_artists /> })}
                            </MusicSectionHead>
                            <div
                                class="mu-p-artist-chart"
                                class=("mu-p-chart-short", move || !all_artists.get())
                            >
                                {replay
                                    .artists
                                    .into_iter()
                                    .map(|entry| {
                                        let pct = compute_bar_width_pct(entry.plays, max_artist_plays);
                                        let href = format!(
                                            "/music/artist/{}",
                                            encode_uri_component(&entry.item.id)
                                        );
                                        let metric = format!(
                                            "{} {} · {}",
                                            format_number_with_commas(entry.plays),
                                            if entry.plays == 1 { "play" } else { "plays" },
                                            format_listening_time(entry.minutes)
                                        );
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-p-artist-bar-row"
                                                on:click=move |_| app.navigate(&href)
                                            >
                                                <span class="mu-p-rank-num">{entry.rank}</span>
                                                <MusicArtwork
                                                    art=entry.item.art
                                                    alt=entry.item.name.clone()
                                                    size=44
                                                    shape=MusicArtworkShape::Circle
                                                />
                                                <div class="mu-p-artist-bar-body">
                                                    <div class="mu-p-artist-bar-top">
                                                        <span class="mu-p-artist-bar-name">{entry.item.name}</span>
                                                        <span class="mu-p-bar-metric">{metric}</span>
                                                    </div>
                                                    <div class="mu-p-bar-track" aria-hidden="true">
                                                        <span
                                                            class="mu-p-bar-fill"
                                                            style:width=format!("{pct}%")
                                                        ></span>
                                                    </div>
                                                </div>
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        </section>
                    })}

                    </div>

                    {(!replay.albums.is_empty()).then(|| view! {
                        <section class="mu-shelf" aria-label="Top albums">
                            <MusicSectionHead title="Top Albums" />
                            <div class="mu-shelf-grid">
                                {replay
                                    .albums
                                    .into_iter()
                                    .map(|entry| {
                                        let stat = format!(
                                            "{} {} · {}",
                                            format_number_with_commas(entry.plays),
                                            if entry.plays == 1 { "play" } else { "plays" },
                                            format_listening_time(entry.minutes)
                                        );
                                        view! {
                                            <div class="mu-p-ranked-album">
                                                <span class="mu-p-ranked-album-stat">
                                                    <span class="mu-p-rank-num">{entry.rank}</span>
                                                    {stat}
                                                </span>
                                                <AlbumCard album=entry.item />
                                            </div>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        </section>
                    })}

                    {(!streaks.is_empty() || !achievements.is_empty()).then(|| view! {
                        <section class="mu-shelf" aria-label="Streaks and milestones">
                            <MusicSectionHead title="Milestones" />
                            <div class="mu-p-milestone-grid">
                                {streaks
                                    .into_iter()
                                    .map(|m| (IconName::Flame, m))
                                    .chain(achievements.into_iter().map(|m| (IconName::Award, m)))
                                    .map(|(icon, m)| view! {
                                        <article class="mu-p-milestone-card">
                                            <span class="mu-p-milestone-icon" aria-hidden="true">
                                                <Icon name=icon />
                                            </span>
                                            <div class="mu-p-milestone-copy">
                                                <span class="mu-p-milestone-title">{m.title}</span>
                                                <p class="mu-p-milestone-detail">{m.detail}</p>
                                            </div>
                                        </article>
                                    })
                                    .collect_view()}
                            </div>
                        </section>
                    })}
                </>
            })}
        </>
    }
}

#[component]
pub fn MusicReplayPage(period: Option<String>) -> impl IntoView {
    let controller = ReplayController::new(period.clone());
    let initial = StoredValue::new(period);

    Effect::new(move |_| {
        controller.load(initial.get_value());
    });

    on_cleanup(move || controller.abort());

    view! {
        <section class="mu-section mu-p-replay-page">
            <MusicBackLink fallback_href="/music" label="Listen Now" />
            {move || match controller.state.get() {
                ReplayState::Loading => view! {
                    <>
                        <MusicPageHeader title="Replay" />
                        <MusicLoading kind=MusicLoadingKind::Numbers />
                    </>
                }.into_any(),
                ReplayState::Error(err) => view! {
                    <>
                        <MusicPageHeader title="Replay" />
                        <LibraryLoadFailed
                            what="your Replay"
                            err=err.message
                            on_retry=Callback::new(move |()| {
                                controller.load(controller.selected_period.get_untracked())
                            })
                        />
                    </>
                }.into_any(),
                ReplayState::NotEnoughData(replay) => view! {
                    <ReplayBody replay=replay controller=controller sparse=true />
                }.into_any(),
                ReplayState::Ready(replay) => view! {
                    <ReplayBody replay=replay controller=controller sparse=false />
                }.into_any(),
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{
        MusicAlbumSummary, MusicArtistRef, MusicArtistSummary, MusicReplayEntry, MusicTrack,
    };

    fn sample_replay() -> MusicReplay {
        MusicReplay {
            available_periods: vec![
                "2026".into(),
                "2025".into(),
                "2026-12".into(),
                "2026-11".into(),
            ],
            period: "2026-12".into(),
            minutes: 432,
            plays: 142,
            songs: vec![
                MusicReplayEntry {
                    rank: 1,
                    item: MusicTrack {
                        track_ref: "trk_1".into(),
                        title: "Neon Drift".into(),
                        artists: vec![MusicArtistRef {
                            id: Some("art_1".into()),
                            name: "The Midnight Signal".into(),
                        }],
                        ..Default::default()
                    },
                    plays: 18,
                    minutes: 62,
                },
                MusicReplayEntry {
                    rank: 2,
                    item: MusicTrack {
                        track_ref: "trk_2".into(),
                        title: "Harbor Rain".into(),
                        artists: vec![MusicArtistRef {
                            id: Some("art_2".into()),
                            name: "A Quiet Harbor".into(),
                        }],
                        ..Default::default()
                    },
                    plays: 1,
                    minutes: 4,
                },
            ],
            albums: vec![MusicReplayEntry {
                rank: 1,
                item: MusicAlbumSummary {
                    id: "alb_1".into(),
                    title: "Coastline".into(),
                    artists: vec![MusicArtistRef {
                        id: Some("art_1".into()),
                        name: "The Midnight Signal".into(),
                    }],
                    ..Default::default()
                },
                plays: 28,
                minutes: 95,
            }],
            artists: vec![MusicReplayEntry {
                rank: 1,
                item: MusicArtistSummary {
                    id: "art_1".into(),
                    name: "The Midnight Signal".into(),
                    ..Default::default()
                },
                plays: 32,
                minutes: 112,
            }],
            milestones: vec![
                MusicReplayMilestone {
                    id: "streak_longest".into(),
                    title: "12-Day Listening Streak".into(),
                    detail: "Longest consecutive days listening in December 2026 (Dec 1–12, 2026)."
                        .into(),
                    achieved_at: Some("2026-12-12T20:00:00Z".into()),
                },
                MusicReplayMilestone {
                    id: "plays_100".into(),
                    title: "100 Songs Played".into(),
                    detail: "Crossed 100 plays in December 2026.".into(),
                    achieved_at: Some("2026-12-10T18:00:00Z".into()),
                },
            ],
        }
    }

    #[test]
    fn url_clamps_timezone_and_encodes_period() {
        assert_eq!(
            build_replay_url(None, -300),
            "/api/hub/music/replay?tz_offset_min=-300"
        );
        assert_eq!(
            build_replay_url(Some("2026-12"), 540),
            "/api/hub/music/replay?period=2026-12&tz_offset_min=540"
        );
        assert_eq!(
            build_replay_url(Some("  "), 9_999),
            "/api/hub/music/replay?tz_offset_min=840"
        );
        assert_eq!(
            build_replay_url(None, -9_999),
            "/api/hub/music/replay?tz_offset_min=-720"
        );
        assert_eq!(build_replay_route(None), "/music/replay");
        assert_eq!(
            build_replay_route(Some("2026-12")),
            "/music/replay?period=2026-12"
        );
    }

    #[test]
    fn period_and_number_formatters_cover_all_shapes() {
        assert_eq!(format_period_label("2026"), "2026");
        assert_eq!(format_period_label("2026-01"), "January 2026");
        assert_eq!(format_period_label("2026-12"), "December 2026");
        assert_eq!(format_period_label(""), "This Year");

        assert_eq!(format_short_month_label("2026-01", false), "Jan");
        assert_eq!(format_short_month_label("2026-12", false), "Dec");
        assert_eq!(format_short_month_label("2025-12", true), "Dec '25");
        assert_eq!(format_short_month_label("2026-02", true), "Feb '26");
        assert_eq!(format_short_month_label("2026", false), "2026");
        assert!(!months_span_multiple_years(&[
            "2026-12".into(),
            "2026-11".into(),
            "2026-01".into(),
        ]));
        assert!(months_span_multiple_years(&[
            "2026-01".into(),
            "2025-12".into(),
        ]));

        let (years, months) = split_available_periods(&[
            "2026".into(),
            "2025".into(),
            "2026-12".into(),
            "2026-11".into(),
            "invalid".into(),
        ]);
        assert_eq!(years, vec!["2026", "2025"]);
        assert_eq!(months, vec!["2026-12", "2026-11"]);

        assert_eq!(format_number_with_commas(0), "0");
        assert_eq!(format_number_with_commas(999), "999");
        assert_eq!(format_number_with_commas(1_000), "1,000");
        assert_eq!(format_number_with_commas(1_234_567), "1,234,567");

        assert_eq!(format_listening_time(0), "0 min");
        assert_eq!(format_listening_time(45), "45 min");
        assert_eq!(format_listening_time(60), "1 hr");
        assert_eq!(format_listening_time(135), "2 hr 15 min");
        assert_eq!(format_listening_time(60_005), "1,000 hr 5 min");

        assert_eq!(compute_bar_width_pct(0, 100), 0);
        assert_eq!(compute_bar_width_pct(10, 0), 0);
        assert_eq!(compute_bar_width_pct(1, 1_000), 4);
        assert_eq!(compute_bar_width_pct(50, 100), 50);
        assert_eq!(compute_bar_width_pct(120, 100), 100);
    }

    #[test]
    fn replay_state_and_share_text_handle_rich_and_sparse_data() {
        let rich = sample_replay();
        assert!(!is_not_enough_data(&rich));
        assert!(matches!(
            evaluate_replay_state(rich.clone()),
            ReplayState::Ready(_)
        ));

        let (streaks, achievements) = partition_milestones(&rich.milestones);
        assert_eq!(streaks.len(), 1);
        assert_eq!(achievements.len(), 1);

        let text = format_replay_share_text(&rich, Some("Taylor (Admin)"));
        assert!(text.contains("Music Replay · December 2026 (Taylor)"));
        assert!(text.contains("142 plays · 7 hr 12 min listened"));
        assert!(text.contains("1. Neon Drift — The Midnight Signal (18 plays)"));
        assert!(text.contains("2. Harbor Rain — A Quiet Harbor (1 play)"));
        assert!(text.contains("1. The Midnight Signal (32 plays)"));
        assert!(text.contains("Top Album: Coastline — The Midnight Signal (28 plays)"));
        assert!(text.contains("Highlights: 12-Day Listening Streak · 100 Songs Played"));
        assert!(text.chars().count() <= REPLAY_SHARE_MAX_CHARS);

        let media = build_replay_chat_media_ref(&rich);
        assert_eq!(media.kind, MediaKind::Music);
        assert_eq!(media.item_id, None);
        assert_eq!(media.year, Some(2026));

        // Sparse / not enough data state
        let sparse = MusicReplay {
            period: "2026-12".into(),
            plays: 2,
            minutes: 6,
            milestones: vec![MusicReplayMilestone {
                id: "not_enough_data".into(),
                title: "Not enough listening data yet".into(),
                detail: "Listen to 3 more songs in 2026-12 to unlock Replay.".into(),
                achieved_at: None,
            }],
            ..Default::default()
        };
        assert!(is_not_enough_data(&sparse));
        assert!(matches!(
            evaluate_replay_state(sparse.clone()),
            ReplayState::NotEnoughData(_)
        ));
        assert_eq!(
            not_enough_data_detail(&sparse),
            "Listen to 3 more songs in 2026-12 to unlock Replay."
        );

        let empty = MusicReplay {
            period: "2027".into(),
            plays: 0,
            minutes: 0,
            ..Default::default()
        };
        let empty_text = format_replay_share_text(&empty, None);
        assert!(empty_text.contains("Music Replay · 2027"));
        assert!(empty_text.contains("No plays recorded"));
    }

    #[test]
    fn filters_replay_months_to_the_chosen_year_only() {
        let years = vec!["2026".to_string(), "2025".to_string()];
        let months = vec![
            "2026-12".to_string(),
            "2026-11".to_string(),
            "2025-12".to_string(),
            "2025-11".to_string(),
        ];
        assert_eq!(
            filter_months_for_year(&months, "2026", &years),
            vec!["2026-12".to_string(), "2026-11".to_string()]
        );
        assert_eq!(
            filter_months_for_year(&months, "2025-11", &years),
            vec!["2025-12".to_string(), "2025-11".to_string()]
        );
        assert_eq!(
            filter_months_for_year(&months, "", &years),
            vec!["2026-12".to_string(), "2026-11".to_string()]
        );
    }
}
