//! `/epg`: Live TV Electronic Program Guide timetable & mobile channel agenda.

use gloo_events::{EventListener, EventListenerOptions};
use gloo_timers::callback::{Interval, Timeout};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    epg_channel_name_is_kids, epg_channel_name_is_movie, epg_channel_name_is_news,
    epg_channel_name_is_sports, epg_label_is_kids, epg_label_is_movie, epg_label_is_news,
    epg_label_is_sports, is_safe_media_id, EpgChannel, EpgGuideResponse, EpgProgram,
    EPG_ALLOWED_BUCKETS, EPG_DEFAULT_HOURS,
};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    fmt_day_separator, fmt_remaining_time, fmt_short_time, focus_by_id, format_runtime,
    get_json_cancellable, iso_to_ms, local_day_key, RequestCanceler,
};
use crate::components::{Callout, Chip, Dot, EmptyState};
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};

/// 7.5px a minute: a half-hour block (221px) holds a typical title on one
/// line and its LIVE/NEW badge and times on the line under it, and an on-air
/// one still has room for both after the now guide well into its slot. Four
/// half hours fill a 1440px window's timeline exactly, as five 180px ones did.
const PX_PER_MINUTE: f64 = 7.5;
const SLOT_MINUTES: f64 = 30.0;
const SLOT_PX: f64 = SLOT_MINUTES * PX_PER_MINUTE;
const MIN_BLOCK_PX: f64 = 28.0;
/// The gutter between neighbouring blocks, split evenly at both ends of each
/// block: a now guide on a half-hour boundary then runs in the gutter rather
/// than over the next block's border, and every edge stays on a whole pixel.
const BLOCK_GAP_PX: f64 = 4.0;
/// How far a block on the window's start edge sits inside the timeline. The
/// timeline starts at the channel divider, where the now guide stands at :00
/// and :30, so the first column keeps the same 8px clear of it as any block
/// keeps inside a panel edge.
const EDGE_INSET_PX: f64 = 8.0;
/// While now is this close to the window's start (and the grid is scrolled to
/// it), the now guide takes the channel divider's place instead of running a
/// pixel or two beside it: the divider gives way and the guide, its stem and
/// the pill's flag are drawn 1px inside the timeline so all 2px show.
const NOW_ON_DIVIDER_PX: f64 = 1.0;
const CLOCK_TICK_MS: u32 = 30_000;
const GRID_SCROLL_ID: &str = "mh-epg-grid-scroll";
const DETAIL_CLOSE_ID: &str = "epg-detail-close";
/// Below this width the guide is a list of channel cards instead of the
/// timetable. The stylesheet switches between them by the same query.
const PHONE_LAYOUT_QUERY: &str = "(max-width: 599px)";
/// A row counts as the one at the top while more than this much of it shows:
/// the timetable's ruler (40px, 44px with large text) covers the rest.
const TOP_ROW_INSET_PX: f64 = 48.0;
/// Scrolling has paused once no scroll event came for this long.
const SCROLL_PAUSE_MS: u32 = 150;
/// Ruler geometry for keeping tick labels clear of the now pill (the current
/// time, as calendars mark it), which shares their band: the pill's width, a
/// tick label's inset and width, and the extra width a day badge adds.
const NOW_PILL_PX: f64 = 48.0;
const NOW_PILL_EDGE_PX: f64 = 24.0;
const TICK_LABEL_INSET_PX: f64 = 8.0;
const TICK_LABEL_PX: f64 = 36.0;
const TICK_DAY_BADGE_PX: f64 = 46.0;
const TICK_CLEARANCE_PX: f64 = 6.0;
/// Within this distance of a tick the now guide stands in for the tick's own
/// line, which would otherwise show beside the pill's stem.
const TICK_LINE_MERGE_PX: f64 = 3.0;
/// An on-air block is crossed by the now guide (2px, drawn over the blocks).
/// Its copy's text keeps this clearance from the line (room for a hanging
/// chevron between them), and sits after the line while at least
/// `NOW_COPY_MIN_PX` of copy room is left there.
const NOW_COPY_GAP_PX: f64 = 16.0;
const NOW_COPY_MIN_PX: f64 = 64.0;
/// A block's copy starts this far in from its edge: 1px border + 10px padding.
const BLOCK_COPY_INSET_PX: f64 = 11.0;
/// A programme that began before the window hangs its chevron in a gutter this
/// wide at the head of its copy (`.mh-epg-prog--clip-left` padding), so the
/// title and the meta line under it keep one left edge, the same as every
/// other block's copy.
const CONT_GUTTER_PX: f64 = 13.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EpgCategory {
    All,
    Live,
    New,
    Movies,
    Sports,
    News,
    Kids,
}

impl EpgCategory {
    const ALL: [EpgCategory; 7] = [
        EpgCategory::All,
        EpgCategory::Live,
        EpgCategory::New,
        EpgCategory::Movies,
        EpgCategory::Sports,
        EpgCategory::News,
        EpgCategory::Kids,
    ];

    fn label(self) -> &'static str {
        match self {
            EpgCategory::All => "All",
            EpgCategory::Live => "Live",
            EpgCategory::New => "New",
            EpgCategory::Movies => "Movies",
            EpgCategory::Sports => "Sports",
            EpgCategory::News => "News",
            EpgCategory::Kids => "Kids",
        }
    }

    fn matches_program(self, prog: &EpgProgram) -> bool {
        let cat = prog.category.as_deref().unwrap_or("").trim();
        match self {
            EpgCategory::All => true,
            EpgCategory::Live => prog.is_live,
            EpgCategory::New => prog.is_new,
            EpgCategory::Movies => {
                prog.is_movie
                    || epg_label_is_movie(cat)
                    || prog.genres.iter().any(|g| epg_label_is_movie(g))
            }
            EpgCategory::Sports => {
                prog.is_sports
                    || epg_label_is_sports(cat)
                    || prog.genres.iter().any(|g| epg_label_is_sports(g))
            }
            EpgCategory::News => {
                prog.is_news
                    || epg_label_is_news(cat)
                    || prog.genres.iter().any(|g| epg_label_is_news(g))
            }
            EpgCategory::Kids => {
                prog.is_kids
                    || epg_label_is_kids(cat)
                    || prog.genres.iter().any(|g| epg_label_is_kids(g))
            }
        }
    }

    fn matches_channel(self, ch: &EpgChannel) -> bool {
        match self {
            EpgCategory::All => true,
            EpgCategory::Live | EpgCategory::New => false,
            EpgCategory::Movies => {
                ch.tags.iter().any(|t| epg_label_is_movie(t)) || epg_channel_name_is_movie(&ch.name)
            }
            EpgCategory::Sports => {
                ch.tags.iter().any(|t| epg_label_is_sports(t))
                    || epg_channel_name_is_sports(&ch.name)
            }
            EpgCategory::News => {
                ch.tags.iter().any(|t| epg_label_is_news(t)) || epg_channel_name_is_news(&ch.name)
            }
            EpgCategory::Kids => {
                ch.tags.iter().any(|t| epg_label_is_kids(t)) || epg_channel_name_is_kids(&ch.name)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChannelMeta {
    id: String,
    name: String,
    number: Option<String>,
    image_url: Option<String>,
}

impl ChannelMeta {
    fn from_channel(ch: &EpgChannel) -> Self {
        Self {
            id: ch.id.clone(),
            name: ch.name.clone(),
            number: ch.number.clone(),
            image_url: ch.image_url.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedProgram {
    channel: ChannelMeta,
    program: EpgProgram,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FilteredChannel {
    channel: EpgChannel,
    /// When `true`, filters are active and non-matching programs should be visually muted on desktop
    /// and omitted from compact mobile cards.
    filter_active: bool,
    matched_program_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct BlockGeometry {
    left_px: f64,
    width_px: f64,
    /// Began before the window, so the block squares its start edge: it runs on
    /// from under the channel column (its title opens with a chevron too).
    clipped_left: bool,
    clipped_right: bool,
}

/// Where a programme stands against the clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Airing {
    Upcoming,
    OnNow,
    Ended,
}

impl Airing {
    fn at(now_ms: f64, start_ms: f64, end_ms: f64) -> Self {
        if now_ms >= end_ms {
            Airing::Ended
        } else if now_ms >= start_ms {
            Airing::OnNow
        } else {
            Airing::Upcoming
        }
    }
}

/// When each programme starts and ends, read from its text once.
fn program_times(programs: &[EpgProgram]) -> Vec<Option<(f64, f64)>> {
    programs
        .iter()
        .map(|p| iso_to_ms(&p.start_at).zip(iso_to_ms(&p.end_at)))
        .collect()
}

/// Where every programme of a channel stands at `now_ms`; `None` for one without
/// usable times. Worked out from the time alone, never from the state before, so
/// it is right however far the clock moved (a laptop woke, a tab came back).
fn airing_states(now_ms: f64, times: &[Option<(f64, f64)>]) -> Vec<Option<Airing>> {
    times
        .iter()
        .map(|time| time.map(|(start, end)| Airing::at(now_ms, start, end)))
        .collect()
}

/// What a phone card shows: the programme on now, the next one and those after
/// it. With nothing on and nothing to come, the first one that is over stands in
/// as the next.
fn card_slots(
    programs: Vec<EpgProgram>,
    states: Vec<Option<Airing>>,
) -> (Option<EpgProgram>, Option<EpgProgram>, Vec<EpgProgram>) {
    let mut on_now = None;
    let mut upcoming = Vec::new();
    let mut first_past = None;
    for (prog, state) in programs.into_iter().zip(states) {
        match state {
            Some(Airing::OnNow) if on_now.is_none() => on_now = Some(prog),
            Some(Airing::Upcoming) => upcoming.push(prog),
            _ => first_past = first_past.or(Some(prog)),
        }
    }
    let up_next = if !upcoming.is_empty() {
        Some(upcoming.remove(0))
    } else if on_now.is_none() {
        first_past
    } else {
        None
    };
    (on_now, up_next, upcoming)
}

fn is_plain_primary_click(ev: &leptos::ev::MouseEvent) -> bool {
    ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key()
}

fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

fn focus_visible_by_id(id: &str) -> bool {
    let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
        .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
    else {
        return false;
    };
    let rect = el.get_bounding_client_rect();
    if rect.width() <= 0.0 && rect.height() <= 0.0 {
        return false;
    }
    el.focus().is_ok()
}

fn restore_focus(
    trigger: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>,
    fallback_ids: &[String],
) {
    let restored = if let Some(Some(el)) = trigger.try_get_value() {
        let rect = el.get_bounding_client_rect();
        if el.is_connected() && (rect.width() > 0.0 || rect.height() > 0.0) {
            let _ = el.focus();
            true
        } else {
            false
        }
    } else {
        false
    };
    let _ = trigger.try_set_value(None);
    if !restored {
        for id in fallback_ids {
            if focus_visible_by_id(id) {
                return;
            }
        }
        if let Some(first) = fallback_ids.first() {
            focus_by_id(first);
        }
    }
}

fn friendly_epg_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("401")
        || lower.contains("expired")
        || lower.contains("unauthorized")
        || lower.contains("sign in")
    {
        "Your sign-in has expired. Sign out and back in to see the guide.".to_string()
    } else if lower.contains("network") || lower.contains("fetch") || lower.contains("connect") {
        "Couldn't reach the server. Check your connection and try again.".to_string()
    } else {
        "We couldn't refresh the TV guide just now. Try again in a moment.".to_string()
    }
}

fn build_program_aria_label(
    title: &str,
    episode: Option<&str>,
    channel_name: &str,
    time_span: &str,
    is_live: bool,
    is_new: bool,
    airing: Airing,
) -> String {
    let mut parts = Vec::new();
    match episode.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ep) => parts.push(format!("{title}, {ep}")),
        None => parts.push(title.to_string()),
    }
    parts.push(format!("on {channel_name}"));
    parts.push(time_span.to_string());
    match airing {
        Airing::Upcoming => {}
        Airing::OnNow => parts.push("On now".to_string()),
        Airing::Ended => parts.push("Ended".to_string()),
    }
    if is_live {
        parts.push("Live".to_string());
    } else if is_new {
        parts.push("New".to_string());
    }
    parts.join(", ")
}

fn program_matches_query(prog: &EpgProgram, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    prog.title.to_lowercase().contains(needle)
        || prog
            .episode_title
            .as_deref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
        || prog
            .category
            .as_deref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
        || prog
            .genres
            .iter()
            .any(|g| g.to_lowercase().contains(needle))
        || prog
            .overview
            .as_deref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
}

fn channel_matches_query(ch: &EpgChannel, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    ch.name.to_lowercase().contains(needle)
        || ch
            .number
            .as_deref()
            .is_some_and(|n| n.to_lowercase().contains(needle))
        || ch.tags.iter().any(|t| t.to_lowercase().contains(needle))
}

fn filter_channels(
    channels: &[EpgChannel],
    cat: EpgCategory,
    raw_query: &str,
) -> Vec<FilteredChannel> {
    let needle = raw_query.trim().to_lowercase();
    let has_cat = cat != EpgCategory::All;
    let has_query = !needle.is_empty();

    if !has_cat && !has_query {
        return channels
            .iter()
            .cloned()
            .map(|channel| FilteredChannel {
                channel,
                filter_active: false,
                matched_program_ids: Vec::new(),
            })
            .collect();
    }

    let mut out = Vec::new();
    for ch in channels {
        let ch_cat_matched = has_cat && cat.matches_channel(ch);
        let ch_query_matched = has_query && channel_matches_query(ch, &needle);
        let matched_ids: Vec<String> = ch
            .programs
            .iter()
            .filter(|p| {
                let cat_ok = !has_cat || cat.matches_program(p) || (has_query && ch_cat_matched);
                if !cat_ok {
                    return false;
                }
                if !has_query {
                    return true;
                }
                ch_query_matched || program_matches_query(p, &needle)
            })
            .map(|p| p.id.clone())
            .collect();

        if !matched_ids.is_empty() {
            let show_all_as_normal = ch_query_matched
                && ch.programs.len() == matched_ids.len()
                && (!has_cat || ch_cat_matched);
            out.push(FilteredChannel {
                channel: ch.clone(),
                filter_active: !show_all_as_normal,
                matched_program_ids: matched_ids,
            });
        } else if (has_cat && ch_cat_matched && !has_query)
            || (ch_query_matched && (!has_cat || ch_cat_matched))
        {
            out.push(FilteredChannel {
                channel: ch.clone(),
                filter_active: false,
                matched_program_ids: Vec::new(),
            });
        }
    }
    out
}

fn compute_block_geometry(
    window_start_ms: f64,
    window_end_ms: f64,
    prog_start_ms: f64,
    prog_end_ms: f64,
) -> Option<BlockGeometry> {
    if !window_start_ms.is_finite()
        || !window_end_ms.is_finite()
        || !prog_start_ms.is_finite()
        || !prog_end_ms.is_finite()
        || window_end_ms <= window_start_ms
        || prog_end_ms <= prog_start_ms
    {
        return None;
    }
    let vis_start = prog_start_ms.max(window_start_ms);
    let vis_end = prog_end_ms.min(window_end_ms);
    if vis_end <= vis_start {
        return None;
    }
    // A block on the window's start edge stands EDGE_INSET_PX clear of it: the
    // now guide runs on that edge (the channel divider) at :00 and :30, so the
    // block never presses against it.
    let start_inset = if vis_start <= window_start_ms {
        EDGE_INSET_PX
    } else {
        BLOCK_GAP_PX / 2.0
    };
    // Both edges land on whole pixels (a quarter hour is 112.5px), so no block
    // edge is drawn soft.
    let left_px =
        (((vis_start - window_start_ms) / 60_000.0) * PX_PER_MINUTE + start_inset).round();
    let right_px =
        (((vis_end - window_start_ms) / 60_000.0) * PX_PER_MINUTE - BLOCK_GAP_PX / 2.0).round();
    let width_px = (right_px - left_px).max(MIN_BLOCK_PX);
    Some(BlockGeometry {
        left_px,
        width_px,
        clipped_left: prog_start_ms < window_start_ms,
        clipped_right: prog_end_ms > window_end_ms,
    })
}

/// Where an on-air block's copy goes so the now guide never crosses it, as
/// `(margin_left, max_width)` in px: after the line while the rest of the block
/// has room for a title, otherwise in the elapsed part before the line.
/// `lead_px` is the gutter the copy opens with before its text (the hanging
/// chevron's): the text, not the gutter, keeps the clearance from the line.
fn now_copy_offsets(
    now_px: f64,
    left_px: f64,
    width_px: f64,
    lead_px: f64,
) -> (Option<f64>, Option<f64>) {
    let into = now_px - left_px;
    if into <= 1.0 || into >= width_px {
        return (None, None);
    }
    let after_room = width_px - into - 1.0 - NOW_COPY_GAP_PX - BLOCK_COPY_INSET_PX;
    // The copy box is border-box: its max width counts the gutter, so the text
    // room before the line is that width less the gutter.
    let before_box = into - 1.0 - NOW_COPY_GAP_PX - BLOCK_COPY_INSET_PX;
    let before_room = before_box - lead_px;
    if after_room >= NOW_COPY_MIN_PX || after_room >= before_room {
        (
            Some((into + 1.0 + NOW_COPY_GAP_PX - BLOCK_COPY_INSET_PX - lead_px).max(0.0)),
            None,
        )
    } else {
        (None, Some(before_box.max(0.0)))
    }
}

fn compute_airing_progress(now_ms: f64, start_ms: f64, end_ms: f64) -> Option<f64> {
    if end_ms <= start_ms || now_ms < start_ms || now_ms >= end_ms {
        return None;
    }
    let pct = ((now_ms - start_ms) / (end_ms - start_ms)) * 100.0;
    Some(pct.clamp(0.0, 100.0))
}

fn compute_duration_mins(start_ms: f64, end_ms: f64) -> u32 {
    if end_ms <= start_ms {
        return 0;
    }
    (((end_ms - start_ms) / 60_000.0).round().max(1.0)) as u32
}

fn format_time_until(now_ms: f64, start_ms: f64) -> String {
    let diff_secs = ((start_ms - now_ms) / 1000.0).ceil() as i64;
    if diff_secs <= 30 {
        return "Starting now".to_string();
    }
    let mins = (diff_secs / 60).max(1) as u32;
    let span = format_runtime(mins);
    format!("Starts in {span}")
}

fn format_local_hhmm_ms(ms: f64) -> String {
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    format!("{:02}:{:02}", d.get_hours(), d.get_minutes())
}

fn format_local_day_label_ms(ms: f64) -> String {
    let d = js_sys::Date::new(&JsValue::from_f64(ms));
    let iso = d.to_iso_string().as_string().unwrap_or_default();
    fmt_day_separator(&iso)
}

/// Where the now pill sits on the ruler: centred on now, or hanging from it like
/// a flag within `NOW_PILL_EDGE_PX` of either end of the window.
fn now_pill_span(now_px: f64, timeline_width_px: f64) -> (f64, f64) {
    if now_px < NOW_PILL_EDGE_PX {
        (now_px, now_px + NOW_PILL_PX)
    } else if now_px > timeline_width_px - NOW_PILL_EDGE_PX {
        (now_px - NOW_PILL_PX, now_px)
    } else {
        (now_px - NOW_PILL_PX / 2.0, now_px + NOW_PILL_PX / 2.0)
    }
}

/// Where the now guide, the pill's stem and its flag are drawn, in px from the
/// window's start, and whether the channel divider gives way to them: at now,
/// or 1px inside the timeline while now is the window's first moment and the
/// grid is scrolled to it (`NOW_ON_DIVIDER_PX`).
fn now_guide_draw_px(now_px: f64, grid_scrolled: bool) -> (f64, bool) {
    if now_px < NOW_ON_DIVIDER_PX && !grid_scrolled {
        (1.0, true)
    } else {
        (now_px, false)
    }
}

/// True when a tick's label would sit under the now pill, so it steps aside
/// (the pill shows the current time in its place).
fn tick_label_under_now_pill(
    tick_px: f64,
    has_day_badge: bool,
    now_px: f64,
    timeline_width_px: f64,
) -> bool {
    let badge_px = if has_day_badge {
        TICK_DAY_BADGE_PX
    } else {
        0.0
    };
    let label_start = tick_px + TICK_LABEL_INSET_PX;
    let label_end = label_start + TICK_LABEL_PX + badge_px;
    let (pill_start, pill_end) = now_pill_span(now_px, timeline_width_px);
    pill_start < label_end + TICK_CLEARANCE_PX && pill_end + TICK_CLEARANCE_PX > label_start
}

/// True when the now guide falls on a tick: the tick's line gives way to the
/// guide and the pill's stem instead of running beside them.
fn tick_line_under_now(tick_px: f64, now_px: f64) -> bool {
    (now_px - tick_px).abs() < TICK_LINE_MERGE_PX
}

fn element_by_id(id: &str) -> Option<web_sys::Element> {
    web_sys::window()?.document()?.get_element_by_id(id)
}

/// The element that scrolls the channels, and the channels in it (rows of the
/// timetable or phone cards), in order.
fn channels_on_page(phone: bool) -> Option<(web_sys::Element, web_sys::NodeList)> {
    let (scroller, channel) = if phone {
        ("main-content", ".mh-epg-card")
    } else {
        (GRID_SCROLL_ID, ".mh-epg-row")
    };
    let scroller = element_by_id(scroller)?;
    let channels = scroller.query_selector_all(channel).ok()?;
    Some((scroller, channels))
}

/// The first of `count` rows, stacked in order, whose bottom edge lies below `top`.
fn first_row_below(count: u32, top: f64, bottom_of: impl Fn(u32) -> f64) -> Option<u32> {
    let (mut low, mut high) = (0, count);
    while low < high {
        let mid = low + (high - low) / 2;
        if bottom_of(mid) > top {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    (low < count).then_some(low)
}

/// Which channel is at the top of the visible part.
fn top_channel(phone: bool) -> Option<u32> {
    let (scroller, channels) = channels_on_page(phone)?;
    let top = scroller.get_bounding_client_rect().top() + TOP_ROW_INSET_PX;
    first_row_below(channels.length(), top, |i| {
        channels
            .item(i)
            .and_then(|row| row.dyn_into::<web_sys::Element>().ok())
            .map_or(0.0, |row| row.get_bounding_client_rect().bottom())
    })
}

/// Scroll channel `index` to the top of the visible part.
fn scroll_to_channel(phone: bool, index: u32) {
    let Some((scroller, channels)) = channels_on_page(phone) else {
        return;
    };
    let Some(row) = channels
        .item(index)
        .and_then(|row| row.dyn_into::<web_sys::Element>().ok())
    else {
        return;
    };
    let covered = scroller
        .query_selector(".mh-epg-ruler-row")
        .ok()
        .flatten()
        .map_or(8.0, |ruler| ruler.get_bounding_client_rect().height());
    let by =
        row.get_bounding_client_rect().top() - scroller.get_bounding_client_rect().top() - covered;
    scroller.set_scroll_top(scroller.scroll_top() + by.round() as i32);
}

fn scroll_grid_to_now(window_start_ms: f64, window_end_ms: f64, now_ms: f64) {
    let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(GRID_SCROLL_ID))
    else {
        return;
    };
    let clamped_now = now_ms.clamp(window_start_ms, window_end_ms);
    let now_px = ((clamped_now - window_start_ms) / 60_000.0) * PX_PER_MINUTE;
    let target = if now_px <= SLOT_PX * 1.5 {
        0
    } else {
        (now_px - SLOT_PX).max(0.0).round() as i32
    };
    el.set_scroll_left(target);
}

/// Programmes running past the scroller's right edge end their copy with an
/// ellipsis at that edge instead of being sliced mid-glyph, and (when there is
/// room for copy) mark the block `data-runs-on` so its title line ends with a
/// chevron there. All rects are read before any width is written, so one pass
/// costs a single layout.
fn fit_edge_copy() {
    let Some(scroller) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(GRID_SCROLL_ID))
    else {
        return;
    };
    let frame = scroller.get_bounding_client_rect();
    let edge =
        frame.left() + f64::from(scroller.client_left()) + f64::from(scroller.client_width());
    let Ok(copies) = scroller.query_selector_all(".mh-epg-prog-content") else {
        return;
    };
    let mut fits: Vec<(web_sys::HtmlElement, web_sys::Element, Option<f64>)> = Vec::new();
    for i in 0..copies.length() {
        let Some(copy) = copies
            .item(i)
            .and_then(|n| n.dyn_into::<web_sys::HtmlElement>().ok())
        else {
            continue;
        };
        let Some(block) = copy.parent_element() else {
            continue;
        };
        let block_rect = block.get_bounding_client_rect();
        // Under 48px there is no room for a word: the sliver stays blank.
        let room = (block_rect.right() > edge + 0.5 && block_rect.left() < edge).then(|| {
            let px = edge - copy.get_bounding_client_rect().left() - 8.0;
            if px < 48.0 {
                0.0
            } else {
                px
            }
        });
        fits.push((copy, block, room));
    }
    for (copy, block, room) in fits {
        let style = copy.style();
        match room {
            Some(px) => {
                let _ = style.set_property("--mh-epg-copy-max", &format!("{px:.0}px"));
            }
            None => {
                let _ = style.remove_property("--mh-epg-copy-max");
            }
        }
        if room.is_some_and(|px| px > 0.0) {
            let _ = block.set_attribute("data-runs-on", "true");
        } else {
            let _ = block.remove_attribute("data-runs-on");
        }
    }
}

#[component]
fn ChannelLogo(image_url: Option<String>, name: String, number: Option<String>) -> impl IntoView {
    let failed = RwSignal::new(false);
    let fallback_label = number
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::api::initials(&name));

    view! {
        <span class="mh-epg-ch-logo" aria-hidden="true">
            {move || match (&image_url, failed.get()) {
                (Some(url), false) if !url.trim().is_empty() => view! {
                    <img
                        class="mh-epg-ch-logo-img"
                        src=url.clone()
                        alt=""
                        loading="lazy"
                        on:error=move |_| failed.set(true)
                    />
                }
                .into_any(),
                _ => view! {
                    <span class="mh-epg-ch-logo-fallback">{fallback_label.clone()}</span>
                }
                .into_any(),
            }}
        </span>
    }
}

#[component]
fn ProgramDetailModal(
    selected: RwSignal<Option<SelectedProgram>>,
    now_ms: RwSignal<f64>,
) -> impl IntoView {
    let ctx = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let last_prog_id = StoredValue::new(None::<String>);

    Effect::new(move |prev: Option<bool>| {
        let current = selected.get();
        let is_open = current.is_some();
        if let Some(ref item) = current {
            last_prog_id.set_value(Some(format!("{}-{}", item.channel.id, item.program.id)));
        }
        if is_open && prev != Some(true) {
            trigger_el.set_value(active_html_element());
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if selected.try_get_untracked().flatten().is_some() {
                    focus_by_id(DETAIL_CLOSE_ID);
                }
            });
        } else if !is_open && prev == Some(true) {
            let fallbacks = last_prog_id
                .try_get_value()
                .flatten()
                .map(|key| vec![format!("epg-prog-{key}"), format!("epg-m-prog-{key}")])
                .unwrap_or_default();
            restore_focus(trigger_el, &fallbacks);
        }
        is_open
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && selected.try_get_untracked().flatten().is_some() {
            ev.prevent_default();
            ev.stop_propagation();
            let _ = selected.try_set(None);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    view! {
        <Show when=move || selected.get().is_some()>
            <div
                class="mh-backdrop mh-epg-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    let pressed = backdrop_pressed.get_value();
                    backdrop_pressed.set_value(false);
                    if pressed && ev.target() == ev.current_target() {
                        selected.set(None);
                    }
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mh-epg-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="epg-detail-title"
                    on:keydown=move |ev| {
                        if ev.key() == "Escape" {
                            ev.prevent_default();
                            ev.stop_propagation();
                            selected.set(None);
                            return;
                        }
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    {move || {
                        selected.get().map(|sel| {
                            let ch = sel.channel;
                            let prog = sel.program;

                            let start_ms = iso_to_ms(&prog.start_at);
                            let end_ms = iso_to_ms(&prog.end_at);
                            let duration_label = match (start_ms, end_ms) {
                                (Some(s), Some(e)) => {
                                    let mins = compute_duration_mins(s, e);
                                    let formatted = format_runtime(mins);
                                    if formatted.is_empty() {
                                        "—".to_string()
                                    } else {
                                        formatted
                                    }
                                }
                                _ => "—".to_string(),
                            };
                            let day_label = fmt_day_separator(&prog.start_at);
                            let time_range = format!(
                                "{} – {}",
                                fmt_short_time(&prog.start_at),
                                fmt_short_time(&prog.end_at)
                            );
                            let air_time_full = if day_label.is_empty() {
                                time_range.clone()
                            } else {
                                format!("{day_label} · {time_range}")
                            };
                            let end_at_for_status = prog.end_at.clone();
                            let end_at_for_bar = prog.end_at.clone();

                            let meta_text = [
                                prog.category
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty()),
                                prog.official_rating
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty()),
                            ]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" · ");
                            let has_meta_bar = prog.is_live || prog.is_new || !meta_text.is_empty();

                            let ch_eyebrow = match ch.number.as_deref() {
                                Some(num) => format!("CH {num} · {}", ch.name),
                                None => ch.name.clone(),
                            };
                            let playable = is_safe_media_id(&ch.id);
                            let watch_href = format!("/watch/{}", ch.id);
                            let watch_ch_id = ch.id.clone();
                            let watch_aria = format!("Watch channel {}", ch.name);

                            view! {
                                <>
                                    <div class="mh-dialog-head">
                                        <div class="mh-dialog-head-copy">
                                            <div class="mh-epg-detail-eyebrow">
                                                <ChannelLogo
                                                    image_url=ch.image_url.clone()
                                                    name=ch.name.clone()
                                                    number=ch.number.clone()
                                                />
                                                <span>{ch_eyebrow}</span>
                                            </div>
                                            <h2 id="epg-detail-title" class="mh-dialog-title">
                                                {prog.title.clone()}
                                            </h2>
                                            {prog.episode_title.clone().map(|ep| view! {
                                                <p class="mh-dialog-sub">{ep}</p>
                                            })}
                                        </div>
                                        <button
                                            id=DETAIL_CLOSE_ID
                                            type="button"
                                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                                            data-variant="ghost"
                                            aria-label="Close program details"
                                            on:click=move |_| selected.set(None)
                                        >
                                            <Icon name=IconName::X class="af-icon--sm" />
                                        </button>
                                    </div>

                                    <div class="mh-dialog-body mh-epg-detail-body">
                                        {has_meta_bar.then(|| view! {
                                            <div class="mh-epg-detail-badges">
                                                {prog.is_live.then(|| view! {
                                                    <Chip tone="bad" small=true>
                                                        <Dot tone="bad" />
                                                        "Live"
                                                    </Chip>
                                                })}
                                                {(!prog.is_live && prog.is_new).then(|| view! {
                                                    <Chip tone="accent" small=true>"New"</Chip>
                                                })}
                                                {(!meta_text.is_empty()).then(|| view! {
                                                    <span class="mh-epg-detail-meta-text">{meta_text}</span>
                                                })}
                                            </div>
                                        })}

                                        <dl class="af-v2-facts mh-epg-detail-facts">
                                            <div class="af-v2-fact">
                                                <dt class="af-v2-fact-label">"When"</dt>
                                                <dd class="af-v2-fact-value">{air_time_full}</dd>
                                            </div>
                                            <div class="af-v2-fact">
                                                <dt class="af-v2-fact-label">"Length"</dt>
                                                <dd class="af-v2-fact-value">{duration_label}</dd>
                                            </div>
                                            <div class="af-v2-fact">
                                                <dt class="af-v2-fact-label">"Status"</dt>
                                                <dd class="af-v2-fact-value">
                                                    {move || {
                                                        let now = now_ms.get();
                                                        match (start_ms, end_ms) {
                                                            (Some(s), Some(e)) if now >= s && now < e => {
                                                                match fmt_remaining_time(&end_at_for_status) {
                                                                    Some(rem) => format!("On now · {rem}"),
                                                                    None => "On now".to_string(),
                                                                }
                                                            }
                                                            (Some(s), _) if now < s => format_time_until(now, s),
                                                            (Some(_), Some(e)) if now >= e => "Ended".to_string(),
                                                            _ => "Scheduled".to_string(),
                                                        }
                                                    }}
                                                </dd>
                                            </div>
                                        </dl>

                                        {move || {
                                            let now = now_ms.get();
                                            let progress = match (start_ms, end_ms) {
                                                (Some(s), Some(e)) => compute_airing_progress(now, s, e),
                                                _ => None,
                                            };
                                            progress.map(|pct| {
                                                let value_text = match fmt_remaining_time(&end_at_for_bar) {
                                                    Some(rem) => format!("{pct:.0}% complete, {rem}"),
                                                    None => format!("{pct:.0}% complete"),
                                                };
                                                view! {
                                                    <div class="mh-epg-detail-progress">
                                                        <div
                                                            class="af-v2-meter"
                                                            role="progressbar"
                                                            aria-label="Broadcast progress"
                                                            aria-valuemin="0"
                                                            aria-valuemax="100"
                                                            aria-valuenow=format!("{pct:.0}")
                                                            aria-valuetext=value_text
                                                        >
                                                            <div
                                                                class="af-v2-meter-fill"
                                                                style:width=format!("{pct:.1}%")
                                                            ></div>
                                                        </div>
                                                    </div>
                                                }
                                            })
                                        }}

                                        <div class="mh-epg-detail-overview">
                                            {match prog.overview.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                                Some(text) => view! {
                                                    <p class="mh-epg-detail-synopsis">{text.to_string()}</p>
                                                }.into_any(),
                                                None => view! {
                                                    <p class="mh-epg-detail-synopsis mh-epg-detail-synopsis--empty">
                                                        "No description for this one."
                                                    </p>
                                                }.into_any(),
                                            }}
                                        </div>
                                    </div>

                                    <div class="mh-dialog-foot mh-epg-detail-foot">
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            on:click=move |_| selected.set(None)
                                        >
                                            "Close"
                                        </button>
                                        {playable.then(|| {
                                            let nav_href = watch_href.clone();
                                            view! {
                                                <a
                                                    class="af-v2-btn-primary"
                                                    href=watch_href
                                                    aria-label=watch_aria
                                                    on:click=move |ev| {
                                                        if is_plain_primary_click(&ev) {
                                                            ev.prevent_default();
                                                            if is_safe_media_id(&watch_ch_id) {
                                                                selected.set(None);
                                                                ctx.navigate(&nav_href);
                                                            }
                                                        }
                                                    }
                                                >
                                                    <Icon name=IconName::Play class="af-icon--sm" />
                                                    <span>"Watch channel"</span>
                                                </a>
                                            }
                                        })}
                                    </div>
                                </>
                            }
                        })
                    }}
                </div>
            </div>
        </Show>
    }
}

#[component]
fn EpgSkeleton() -> impl IntoView {
    view! {
        <div class="af-v2-panel mh-epg-skeleton" role="status" aria-busy="true">
            <span class="af-sr-only">"Loading TV guide…"</span>
            <div class="mh-epg-skeleton-ruler" aria-hidden="true">
                <span class="af-v2-skeleton mh-epg-skel-ch"></span>
                <span class="af-v2-skeleton mh-epg-skel-slot"></span>
                <span class="af-v2-skeleton mh-epg-skel-slot"></span>
                <span class="af-v2-skeleton mh-epg-skel-slot"></span>
            </div>
            {(0..6)
                .map(|_| {
                    view! {
                        <div class="mh-epg-skeleton-row" aria-hidden="true">
                            <span class="af-v2-skeleton mh-epg-skel-ch"></span>
                            <span class="af-v2-skeleton mh-epg-skel-prog mh-epg-skel-prog--wide"></span>
                            <span class="af-v2-skeleton mh-epg-skel-prog"></span>
                            <span class="af-v2-skeleton mh-epg-skel-prog"></span>
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[component]
pub fn EpgPage() -> impl IntoView {
    let ctx = crate::app();

    let hours = RwSignal::new(EPG_DEFAULT_HOURS);
    let guide = RwSignal::new(None::<EpgGuideResponse>);
    let loading = RwSignal::new(true);
    let refreshing = RwSignal::new(false);
    let load_error = RwSignal::new(None::<String>);
    let last_refreshed = RwSignal::new(None::<String>);
    let search_query = RwSignal::new(String::new());
    let category = RwSignal::new(EpgCategory::All);
    let now_ms = RwSignal::new(js_sys::Date::now());
    // True once the desktop grid is scrolled sideways: the now guide then no
    // longer stands at the channel divider (see now_guide_draw_px).
    let grid_scrolled = RwSignal::new(false);
    let selected = RwSignal::new(None::<SelectedProgram>);
    let has_auto_scrolled = StoredValue::new(false);

    let canceler = StoredValue::new_local(RequestCanceler::new());

    let clock_ticker = StoredValue::new_local(Some(Interval::new(CLOCK_TICK_MS, move || {
        let _ = now_ms.try_set(js_sys::Date::now());
    })));
    on_cleanup(move || {
        let _ = clock_ticker.try_set_value(None);
        if let Some(c) = canceler.try_get_value() {
            c.abort();
        }
    });

    let fetch_guide = move |target_hours: u32, force_refresh: bool| {
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        let is_initial = guide.try_get_untracked().flatten().is_none();
        if is_initial {
            let _ = loading.try_set(true);
        }
        let _ = refreshing.try_set(true);
        let _ = load_error.try_set(None);

        let url = if force_refresh {
            format!("/api/hub/epg/guide?hours={target_hours}&refresh=1")
        } else {
            format!("/api/hub/epg/guide?hours={target_hours}")
        };

        spawn_local(async move {
            let Some(outcome) = get_json_cancellable::<EpgGuideResponse>(&url, &c).await else {
                return;
            };
            let _ = loading.try_set(false);
            let _ = refreshing.try_set(false);
            match outcome {
                Ok(resp) => {
                    let ws_ms = iso_to_ms(&resp.window_start);
                    let we_ms = iso_to_ms(&resp.window_end);
                    let _ = guide.try_set(Some(resp));
                    let now = js_sys::Date::now();
                    let _ = now_ms.try_set(now);
                    let stamp = format_local_hhmm_ms(now);
                    let _ = last_refreshed.try_set(Some(format!("Updated {stamp}")));
                    if !has_auto_scrolled.try_get_value().unwrap_or(true) {
                        let _ = has_auto_scrolled.try_set_value(true);
                        if let (Some(ws), Some(we)) = (ws_ms, we_ms) {
                            spawn_local(async move {
                                TimeoutFuture::new(0).await;
                                scroll_grid_to_now(ws, we, now);
                            });
                        }
                    }
                }
                Err(err) => {
                    let _ = load_error.try_set(Some(err.message));
                }
            }
        });
    };

    Effect::new(move |_| {
        let h = hours.get();
        fetch_guide(h, false);
    });

    let scroll_to_now = move |now: f64| {
        let hours = guide.with_untracked(|opt| {
            let g = opt.as_ref()?;
            iso_to_ms(&g.window_start).zip(iso_to_ms(&g.window_end))
        });
        if let Some((ws, we)) = hours {
            scroll_grid_to_now(ws, we, now);
        }
    };

    let jump_to_now = move |_| {
        let now = js_sys::Date::now();
        now_ms.set(now);
        scroll_to_now(now);
        if let Some(mobile) = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id("mh-epg-mobile-list"))
        {
            mobile.set_scroll_top(0);
        }
    };

    let filtered_channels = Memo::new(move |_| {
        let cat = category.get();
        let q = search_query.get();
        guide.with(|opt| {
            opt.as_ref()
                .map(|g| filter_channels(&g.channels, cat, &q))
                .unwrap_or_default()
        })
    });

    let has_active_filters = Memo::new(move |_| {
        category.get() != EpgCategory::All || !search_query.get().trim().is_empty()
    });

    // One layout is on the page at a time: the timetable, or the phone's cards.
    let phone_query = web_sys::window()
        .and_then(|w| w.match_media(PHONE_LAYOUT_QUERY).ok())
        .flatten();
    let phone = RwSignal::new(phone_query.as_ref().is_some_and(|q| q.matches()));
    let phone_listener = StoredValue::new_local(phone_query.map(|query| {
        let target = query.clone();
        EventListener::new(&target, "change", move |_| {
            let _ = phone.try_set(query.matches());
        })
    }));

    // Where the reader is, to stay there when the layout changes: the channel at
    // the top, and how far the timetable was scrolled sideways. Scroll events do
    // not bubble, so the page's own scroller is heard on the way down. Finding
    // the channel reads the layout, so it waits until scrolling has paused.
    let place = StoredValue::new(0u32);
    let grid_left = StoredValue::new(None::<i32>);
    let place_timer = StoredValue::new_local(None::<Timeout>);
    let scroll_listener = StoredValue::new_local(web_sys::window().map(|window| {
        let options = EventListenerOptions::run_in_capture_phase();
        EventListener::new_with_options(&window, "scroll", options, move |_| {
            // A timer that is replaced is cancelled.
            place_timer.set_value(Some(Timeout::new(SCROLL_PAUSE_MS, move || {
                if let Some(top) = phone.try_get_untracked().and_then(top_channel) {
                    place.set_value(top);
                }
            })));
        })
    }));
    on_cleanup(move || {
        let _ = phone_listener.try_set_value(None);
        let _ = scroll_listener.try_set_value(None);
        let _ = place_timer.try_set_value(None);
    });
    Effect::new(move |was_phone: Option<bool>| {
        let phone = phone.get();
        if was_phone.is_some_and(|was| was != phone) {
            let channel = place.get_value();
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                scroll_to_channel(phone, channel);
                if let (Some(grid), Some(left)) =
                    (element_by_id(GRID_SCROLL_ID), grid_left.try_get_value())
                {
                    match left {
                        Some(left) => grid.set_scroll_left(left),
                        None => scroll_to_now(js_sys::Date::now()),
                    }
                    let _ = grid_scrolled.try_set(grid.scroll_left() > 0);
                }
            });
        }
        phone
    });

    // Re-fit edge copy at most once a frame: after the grid scrolls, resizes,
    // or renders a new set of rows.
    let fit_queued = StoredValue::new(false);
    let queue_fit = move || {
        if fit_queued.try_get_value().unwrap_or(true) {
            return;
        }
        fit_queued.set_value(true);
        request_animation_frame(move || {
            let _ = fit_queued.try_set_value(false);
            fit_edge_copy();
        });
    };
    crate::dialog::use_debounced_resize(120, queue_fit);
    Effect::new(move |_| {
        filtered_channels.track();
        phone.track();
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            queue_fit();
        });
    });

    // Each channel gets a clock of its own, fed from here. Whatever reads a signal
    // leaves and rejoins its list of readers when it runs again, and the framework
    // renumbers the whole list each time: with a few thousand readers on one clock,
    // every tick held the page up for seconds.
    let channel_clocks = StoredValue::new(Vec::<RwSignal<f64>>::new());
    Effect::new(move |_| {
        let now = now_ms.get();
        channel_clocks.with_value(|clocks| {
            for clock in clocks {
                let _ = clock.try_set(now);
            }
        });
    });

    let clear_filters = move |_| {
        category.set(EpgCategory::All);
        search_query.set(String::new());
    };

    view! {
        <section class="af-page mh-epg" data-ui="v2">
            <header class="af-v2-page-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">"TV Guide"</h1>
                    <p class="af-v2-lede">
                        "See what's on now and what's coming up, then jump straight in."
                    </p>
                    {move || {
                        guide.with(|opt| {
                            opt.as_ref().map(|g| {
                                let total = g.channels.len();
                                let shown = filtered_channels.get().len();
                                let count_copy = if has_active_filters.get() {
                                    format!("{shown} of {total} channels")
                                } else if total == 1 {
                                    "1 channel".to_string()
                                } else {
                                    format!("{total} channels")
                                };
                                let range_copy = format!(
                                    "{} – {}",
                                    fmt_short_time(&g.window_start),
                                    fmt_short_time(&g.window_end)
                                );
                                let tone = if g.jellyfin_error.is_some() {
                                    "warn"
                                } else {
                                    "ok"
                                };
                                view! {
                                    <div class="mh-epg-meta-row">
                                        <span class="mh-epg-status-inline">
                                            <Dot tone=tone />
                                            <span>{count_copy}</span>
                                        </span>
                                        <span class="mh-epg-meta-sep" aria-hidden="true">"·"</span>
                                        <span class="mh-epg-meta-range">{range_copy}</span>
                                        {move || {
                                            last_refreshed.get().map(|stamp| view! {
                                                <>
                                                    <span class="mh-epg-meta-sep mh-epg-meta-sep--updated" aria-hidden="true">"·"</span>
                                                    <span class="mh-epg-meta-updated" aria-live="polite">
                                                        {stamp}
                                                    </span>
                                                </>
                                            })
                                        }}
                                        // The demo chip closes the line, set apart by a gap
                                        // rather than wedged between two separators.
                                        {g.demo_mode.then(|| view! {
                                            <span class="mh-epg-meta-chip">
                                                <Chip tone="neutral" xs=true>"Demo guide"</Chip>
                                            </span>
                                        })}
                                    </div>
                                }
                            })
                        })
                    }}
                </div>

                // Refresh leads, as on Home and Help & Fixes; Jump to now is the
                // page's one neutral filled action.
                <div class="af-v2-page-actions mh-epg-head-actions">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-page-refresh mh-epg-refresh-btn"
                        data-variant="ghost"
                        title="Refresh"
                        disabled=move || refreshing.get()
                        on:click=move |_| fetch_guide(hours.get_untracked(), true)
                    >
                        <span class=move || if refreshing.get() { "mh-icon-spin" } else { "" }>
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        </span>
                        <span class="af-v2-page-refresh-label">"Refresh"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn mh-epg-jump-btn"
                        on:click=jump_to_now
                    >
                        <Icon name=IconName::Clock class="af-icon--sm" />
                        <span>"Jump to now"</span>
                    </button>
                </div>
            </header>

            <div class="af-v2-panel af-v2-panel--toolbar mh-epg-toolbar" role="region" aria-label="TV guide controls">
                <div class="mh-epg-toolbar-top">
                    <div class="af-v2-seg mh-epg-window-seg" role="group" aria-label="Guide duration">
                        {EPG_ALLOWED_BUCKETS
                            .into_iter()
                            .map(|bucket| {
                                let label = format!("{bucket}h");
                                let aria = format!("Show {bucket} hours");
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if hours.get() == bucket {
                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                            } else {
                                                "af-v2-seg-btn"
                                            }
                                        }
                                        aria-pressed=move || (hours.get() == bucket).to_string()
                                        aria-label=aria
                                        on:click=move |_| {
                                            if hours.get_untracked() != bucket {
                                                hours.set(bucket);
                                            }
                                        }
                                    >
                                        {label}
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>

                    <div class="af-v2-search mh-epg-search">
                        <span class="af-v2-search-icon" aria-hidden="true">
                            <Icon name=IconName::Search class="af-icon--sm" />
                        </span>
                        <input
                            id="epg-search-input"
                            type="search"
                            class="af-v2-input af-v2-input--affix"
                            placeholder="Search the guide…"
                            aria-label="Search the TV guide"
                            prop:value=move || search_query.get()
                            on:input=move |ev| search_query.set(event_target_value(&ev))
                        />
                        <Show when=move || !search_query.get().is_empty()>
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm mh-epg-search-clear"
                                data-variant="ghost"
                                aria-label="Clear search"
                                on:click=move |_| search_query.set(String::new())
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </Show>
                    </div>
                </div>

                // Phones swap the duration segments and the seven category chips
                // for two selects on one row (the Help & Fixes filter pattern).
                <div class="mh-epg-phone-filters">
                    <select
                        class="af-v2-select"
                        aria-label="Filter by category"
                        prop:value=move || category.get().label()
                        on:change=move |ev| {
                            let value = event_target_value(&ev);
                            if let Some(cat) = EpgCategory::ALL.into_iter().find(|c| c.label() == value) {
                                category.set(cat);
                            }
                        }
                    >
                        {EpgCategory::ALL
                            .into_iter()
                            .map(|cat| {
                                let text = if cat == EpgCategory::All { "All programs" } else { cat.label() };
                                view! {
                                    <option value=cat.label() selected=move || category.get() == cat>
                                        {text}
                                    </option>
                                }
                            })
                            .collect_view()}
                    </select>
                    <select
                        class="af-v2-select"
                        aria-label="Guide duration"
                        prop:value=move || hours.get().to_string()
                        on:change=move |ev| {
                            if let Ok(bucket) = event_target_value(&ev).parse::<u32>() {
                                if EPG_ALLOWED_BUCKETS.contains(&bucket) && hours.get_untracked() != bucket {
                                    hours.set(bucket);
                                }
                            }
                        }
                    >
                        {EPG_ALLOWED_BUCKETS
                            .into_iter()
                            .map(|bucket| {
                                view! {
                                    <option value=bucket.to_string() selected=move || hours.get() == bucket>
                                        {format!("{bucket} hours")}
                                    </option>
                                }
                            })
                            .collect_view()}
                    </select>
                </div>

                <div class="mh-epg-filters" role="group" aria-label="Filter by category">
                    {EpgCategory::ALL
                        .into_iter()
                        .map(|cat| {
                            view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if category.get() == cat {
                                            "af-v2-btn af-v2-btn--sm af-v2-btn--active mh-epg-chip-btn"
                                        } else {
                                            "af-v2-btn af-v2-btn--sm mh-epg-chip-btn"
                                        }
                                    }
                                    aria-pressed=move || (category.get() == cat).to_string()
                                    on:click=move |_| category.set(cat)
                                >
                                    {cat.label()}
                                </button>
                            }
                        })
                        .collect_view()}
                    <Show when=move || has_active_filters.get()>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mh-epg-chip-reset"
                            data-variant="ghost"
                            on:click=clear_filters
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                            <span>"Reset"</span>
                        </button>
                    </Show>
                </div>
            </div>

            {move || {
                load_error.get().map(|err| {
                    let msg = friendly_epg_error(&err);
                    view! {
                        <Callout tone="bad" title="The guide isn't loading" body=msg>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                data-variant="ghost"
                                on:click=move |_| fetch_guide(hours.get_untracked(), true)
                            >
                                "Try again"
                            </button>
                        </Callout>
                    }
                })
            }}

            {move || {
                guide.with(|opt| {
                    opt.as_ref().and_then(|g| g.jellyfin_error.clone()).map(|err| {
                        let msg = friendly_epg_error(&err);
                        view! {
                            <Callout tone="warn" title="The guide is having trouble" body=msg>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-variant="ghost"
                                    on:click=move |_| fetch_guide(hours.get_untracked(), true)
                                >
                                    "Retry"
                                </button>
                            </Callout>
                        }
                    })
                })
            }}

            {move || {
                if loading.get() && guide.get().is_none() {
                    return view! { <EpgSkeleton /> }.into_any();
                }

                let Some(g) = guide.get() else {
                    return view! {
                        <EmptyState
                            icon=IconName::Tv
                            title="The guide isn't loading"
                            hint="We couldn't reach your TV guide right now. Try refreshing in a moment."
                        >
                            <button
                                type="button"
                                class="af-v2-btn-primary"
                                on:click=move |_| fetch_guide(hours.get_untracked(), true)
                            >
                                "Retry"
                            </button>
                        </EmptyState>
                    }
                    .into_any();
                };

                if g.channels.is_empty() {
                    return view! {
                        <EmptyState
                            icon=IconName::Radio
                            title="Live TV isn't set up yet"
                            hint="Once your household admin adds Live TV channels, the guide will show up here."
                        >
                            <button
                                type="button"
                                class="af-v2-btn"
                                on:click=move |_| ctx.navigate("/")
                            >
                                "Back to Home"
                            </button>
                        </EmptyState>
                    }
                    .into_any();
                }

                let rows = filtered_channels.get();
                if rows.is_empty() {
                    // The next list starts at the top, without a scroll event.
                    place.set_value(0);
                    grid_left.set_value(None);
                    return view! {
                        <EmptyState
                            icon=IconName::Filter
                            title="Nothing matches"
                            hint="No channels or shows in these hours match your search or category."
                        >
                            <button
                                type="button"
                                class="af-v2-btn"
                                data-tone="accent"
                                on:click=clear_filters
                            >
                                "Clear filters"
                            </button>
                        </EmptyState>
                    }
                    .into_any();
                }

                let window_start_ms =
                    iso_to_ms(&g.window_start).unwrap_or_else(|| now_ms.get_untracked());
                let window_end_ms = iso_to_ms(&g.window_end)
                    .unwrap_or(window_start_ms + f64::from(g.hours) * 3_600_000.0);
                let total_minutes = ((window_end_ms - window_start_ms) / 60_000.0).max(SLOT_MINUTES);
                let timeline_width_px = total_minutes * PX_PER_MINUTE;
                let slot_count = (total_minutes / SLOT_MINUTES).ceil().max(1.0) as usize;

                let ticks: Vec<(f64, String, Option<String>)> = {
                    let mut out = Vec::with_capacity(slot_count);
                    let mut prev_day: Option<i64> = None;
                    for i in 0..slot_count {
                        let tick_ms = window_start_ms + (i as f64) * SLOT_MINUTES * 60_000.0;
                        let left_px = (i as f64) * SLOT_PX;
                        let clock = format_local_hhmm_ms(tick_ms);
                        let iso = js_sys::Date::new(&JsValue::from_f64(tick_ms))
                            .to_iso_string()
                            .as_string()
                            .unwrap_or_default();
                        let day_k = local_day_key(&iso);
                        let day_badge = if i > 0 && day_k.is_some() && day_k != prev_day {
                            Some(format_local_day_label_ms(tick_ms))
                        } else {
                            None
                        };
                        prev_day = day_k;
                        out.push((left_px, clock, day_badge));
                    }
                    out
                };

                let clocks: Vec<_> = rows
                    .iter()
                    .map(|_| RwSignal::new(now_ms.get_untracked()))
                    .collect();
                channel_clocks.set_value(clocks.clone());

                if !phone.get() {
                    view! {
                        <div class="af-v2-panel mh-epg-desktop" role="region" aria-label="TV timetable">
                            <div
                                id=GRID_SCROLL_ID
                                class="mh-epg-grid-scroll af-v2-scroll"
                                on:scroll=move |ev| {
                                    let left = event_target::<web_sys::Element>(&ev).scroll_left();
                                    grid_left.set_value(Some(left));
                                    let scrolled = left > 0;
                                    if grid_scrolled.get_untracked() != scrolled {
                                        grid_scrolled.set(scrolled);
                                    }
                                    queue_fit();
                                }
                            >
                                <div class=move || {
                                    let now = now_ms.get();
                                    let now_px = ((now - window_start_ms) / 60_000.0) * PX_PER_MINUTE;
                                    let in_window = now >= window_start_ms && now <= window_end_ms;
                                    if in_window && now_guide_draw_px(now_px, grid_scrolled.get()).1 {
                                        "mh-epg-grid-inner mh-epg-grid-inner--now-on-divider"
                                    } else {
                                        "mh-epg-grid-inner"
                                    }
                                }>
                                    <div class="mh-epg-ruler-row">
                                        <div class="mh-epg-corner">
                                            <span class="mh-epg-corner-label">"Channels"</span>
                                            <span class="mh-epg-corner-count">{rows.len()}</span>
                                        </div>
                                        <div
                                            class="mh-epg-ruler-track"
                                            style:width=format!("{timeline_width_px:.0}px")
                                        >
                                            {ticks
                                                .into_iter()
                                                .map(|(left_px, clock, day_badge)| {
                                                    let has_day_badge = day_badge.is_some();
                                                    let tick_class = move || {
                                                        let now = now_ms.get();
                                                        let in_window = now >= window_start_ms && now <= window_end_ms;
                                                        let now_px = ((now - window_start_ms) / 60_000.0) * PX_PER_MINUTE;
                                                        let under = in_window
                                                            && tick_label_under_now_pill(
                                                                left_px,
                                                                has_day_badge,
                                                                now_px,
                                                                timeline_width_px,
                                                            );
                                                        let at_now = in_window && tick_line_under_now(left_px, now_px);
                                                        match (under, at_now) {
                                                            (true, true) => "mh-epg-tick mh-epg-tick--under-now mh-epg-tick--at-now",
                                                            (true, false) => "mh-epg-tick mh-epg-tick--under-now",
                                                            (false, true) => "mh-epg-tick mh-epg-tick--at-now",
                                                            (false, false) => "mh-epg-tick",
                                                        }
                                                    };
                                                    view! {
                                                        <div
                                                            class=tick_class
                                                            style:left=format!("{left_px:.1}px")
                                                            style:width=format!("{SLOT_PX:.0}px")
                                                        >
                                                            <span class="mh-epg-tick-time">{clock}</span>
                                                            {day_badge.map(|d| view! {
                                                                <span class="mh-epg-tick-day">{d}</span>
                                                            })}
                                                        </div>
                                                    }
                                                })
                                                .collect_view()}
                                            {move || {
                                                let now = now_ms.get();
                                                if now >= window_start_ms && now <= window_end_ms {
                                                    let (left_px, on_divider) = now_guide_draw_px(
                                                        ((now - window_start_ms) / 60_000.0) * PX_PER_MINUTE,
                                                        grid_scrolled.get(),
                                                    );
                                                    // On the channel divider the pill centres on the guide
                                                    // like a playhead, over the column's edge. Near either
                                                    // end of the window otherwise it hangs from its tick
                                                    // instead of centring on it, so the stem always marks
                                                    // the true time.
                                                    let class = if on_divider {
                                                        "mh-epg-now-pill mh-epg-now-pill--on-divider"
                                                    } else if left_px < NOW_PILL_EDGE_PX {
                                                        "mh-epg-now-pill mh-epg-now-pill--start"
                                                    } else if left_px > timeline_width_px - NOW_PILL_EDGE_PX {
                                                        "mh-epg-now-pill mh-epg-now-pill--end"
                                                    } else {
                                                        "mh-epg-now-pill"
                                                    };
                                                    Some(view! {
                                                        <div
                                                            class=class
                                                            style:left=format!("{left_px:.1}px")
                                                            aria-hidden="true"
                                                        >
                                                            {format_local_hhmm_ms(now)}
                                                        </div>
                                                    })
                                                } else {
                                                    None
                                                }
                                            }}
                                        </div>
                                    </div>

                                    // One now guide runs unbroken down all the rows, over the
                                    // blocks; an on-air block keeps its copy clear of it.
                                    {move || {
                                        let now = now_ms.get();
                                        (now >= window_start_ms && now <= window_end_ms).then(|| {
                                            let (line_px, _) = now_guide_draw_px(
                                                ((now - window_start_ms) / 60_000.0) * PX_PER_MINUTE,
                                                grid_scrolled.get(),
                                            );
                                            view! {
                                                <div
                                                    class="mh-epg-now-line"
                                                    style:left=format!("calc(var(--mh-epg-ch-w) + {line_px:.1}px)")
                                                    aria-hidden="true"
                                                ></div>
                                            }
                                        })
                                    }}

                                    {rows
                                        .into_iter()
                                        .zip(clocks)
                                        .map(|(row, clock)| {
                                            let ch = row.channel;
                                            let ch_meta = ChannelMeta::from_channel(&ch);
                                            let playable = is_safe_media_id(&ch.id);
                                            let watch_href = format!("/watch/{}", ch.id);
                                            let watch_id = ch.id.clone();
                                            let watch_aria = format!("Watch channel {}", ch.name);
                                            let row_aria = match ch.number.as_deref() {
                                                Some(num) => format!("Channel {num}, {}", ch.name),
                                                None => ch.name.clone(),
                                            };
                                            let ch_title_attr = ch.name.clone();
                                            let filter_active = row.filter_active;
                                            let matched_ids = row.matched_program_ids;
                                            let programs = ch.programs;
                                            let no_programs = programs.is_empty();
                                            // The clock moves every half minute, but a block only
                                            // changes when its programme starts or ends.
                                            let times = program_times(&programs);
                                            let states = {
                                                let times = times.clone();
                                                Memo::new(move |_| airing_states(clock.get(), &times))
                                            };

                                            view! {
                                                <div class="mh-epg-row" role="group" aria-label=row_aria>
                                                    <div class="mh-epg-ch-cell">
                                                        <ChannelLogo
                                                            image_url=ch.image_url.clone()
                                                            name=ch.name.clone()
                                                            number=ch.number.clone()
                                                        />
                                                        <div class="mh-epg-ch-copy">
                                                            {ch.number.clone().map(|num| view! {
                                                                <span class="mh-epg-ch-num">{num}</span>
                                                            })}
                                                            <span class="mh-epg-ch-name" title=ch_title_attr>
                                                                {ch.name.clone()}
                                                            </span>
                                                        </div>
                                                        {playable.then(|| {
                                                            let nav_href = watch_href.clone();
                                                            view! {
                                                                <a
                                                                    class="af-v2-icon-btn af-v2-icon-btn--sm mh-epg-ch-play"
                                                                    href=watch_href
                                                                    aria-label=watch_aria
                                                                    title="Watch channel"
                                                                    on:click=move |ev| {
                                                                        if is_plain_primary_click(&ev) {
                                                                            ev.prevent_default();
                                                                            if is_safe_media_id(&watch_id) {
                                                                                ctx.navigate(&nav_href);
                                                                            }
                                                                        }
                                                                    }
                                                                >
                                                                    <Icon name=IconName::Play class="af-icon--sm" />
                                                                </a>
                                                            }
                                                        })}
                                                    </div>

                                                    <div
                                                        class="mh-epg-track"
                                                        style:width=format!("{timeline_width_px:.0}px")
                                                    >
                                                        {no_programs.then(|| view! {
                                                            <div class="mh-epg-track-empty">
                                                                "Nothing listed for these hours."
                                                            </div>
                                                        })}

                                                        {programs
                                                            .into_iter()
                                                            .zip(times)
                                                            .enumerate()
                                                            .filter_map(|(index, (prog, time))| {
                                                                let (p_start, p_end) = time?;
                                                                let airing = move || {
                                                                    states.with(|s| s[index]).unwrap_or(Airing::Upcoming)
                                                                };
                                                                // Begun before the window: a chevron before the
                                                                // title says it runs on from earlier.
                                                                let began_earlier = p_start < window_start_ms;
                                                                let geom = compute_block_geometry(
                                                                    window_start_ms,
                                                                    window_end_ms,
                                                                    p_start,
                                                                    p_end,
                                                                )?;
                                                                let is_matched = !filter_active
                                                                    || matched_ids.iter().any(|id| id == &prog.id);
                                                                let meta_for_click = ch_meta.clone();
                                                                let prog_for_click = prog.clone();
                                                                let btn_id = format!("epg-prog-{}-{}", ch_meta.id, prog.id);
                                                                let time_span = format!(
                                                                    "{}–{}",
                                                                    fmt_short_time(&prog.start_at),
                                                                    fmt_short_time(&prog.end_at)
                                                                );
                                                                // Every block has one shape: the title on one line, and
                                                                // under it the LIVE/NEW badge, the times, then the episode
                                                                // name (or category). The meta line shows whole segments
                                                                // only: one that does not fit wraps out of view rather
                                                                // than ending as a stub.
                                                                let meta_seg = prog
                                                                    .episode_title
                                                                    .as_deref()
                                                                    .map(str::trim)
                                                                    .filter(|s| !s.is_empty())
                                                                    .or_else(|| {
                                                                        prog.category
                                                                            .as_deref()
                                                                            .map(str::trim)
                                                                            .filter(|s| !s.is_empty())
                                                                    })
                                                                    .map(|seg| format!("·\u{a0}{seg}"));
                                                                let sub_time = time_span.clone();
                                                                let show_sub = geom.width_px >= 90.0;
                                                                let aria_title = prog.title.clone();
                                                                let aria_ep = prog.episode_title.clone();
                                                                let aria_ch = ch_meta.name.clone();
                                                                let aria_time = time_span;
                                                                let is_live = prog.is_live;
                                                                let is_new = prog.is_new;
                                                                // Only the block that is on air follows the clock.
                                                                let copy_offsets = move || {
                                                                    if airing() != Airing::OnNow {
                                                                        return (None, None);
                                                                    }
                                                                    let now_px = ((clock.get() - window_start_ms) / 60_000.0)
                                                                        * PX_PER_MINUTE;
                                                                    let lead = if began_earlier { CONT_GUTTER_PX } else { 0.0 };
                                                                    now_copy_offsets(now_px, geom.left_px, geom.width_px, lead)
                                                                };

                                                                Some(view! {
                                                                    <button
                                                                        id=btn_id
                                                                        type="button"
                                                                        class=move || {
                                                                            let mut cls = String::from("mh-epg-prog");
                                                                            match airing() {
                                                                                Airing::Upcoming => {}
                                                                                Airing::OnNow => cls.push_str(" mh-epg-prog--airing"),
                                                                                Airing::Ended => cls.push_str(" mh-epg-prog--past"),
                                                                            }
                                                                            if filter_active && !is_matched {
                                                                                cls.push_str(" mh-epg-prog--dimmed");
                                                                            } else if filter_active && is_matched {
                                                                                cls.push_str(" mh-epg-prog--matched");
                                                                            }
                                                                            if geom.clipped_left {
                                                                                cls.push_str(" mh-epg-prog--clip-left");
                                                                            }
                                                                            if geom.clipped_right {
                                                                                cls.push_str(" mh-epg-prog--clip-right");
                                                                            }
                                                                            cls
                                                                        }
                                                                        style:left=format!("{:.1}px", geom.left_px)
                                                                        style:width=format!("{:.1}px", geom.width_px)
                                                                        aria-label=move || {
                                                                            build_program_aria_label(
                                                                                &aria_title,
                                                                                aria_ep.as_deref(),
                                                                                &aria_ch,
                                                                                &aria_time,
                                                                                is_live,
                                                                                is_new,
                                                                                airing(),
                                                                            )
                                                                        }
                                                                        on:click=move |_| {
                                                                            selected.set(Some(SelectedProgram {
                                                                                channel: meta_for_click.clone(),
                                                                                program: prog_for_click.clone(),
                                                                            }));
                                                                        }
                                                                    >
                                                                        <span
                                                                            class="mh-epg-prog-content"
                                                                            style:margin-left=move || {
                                                                                copy_offsets()
                                                                                    .0
                                                                                    .map(|px| format!("{px:.1}px"))
                                                                                    .unwrap_or_default()
                                                                            }
                                                                            style:max-width=move || {
                                                                                copy_offsets()
                                                                                    .1
                                                                                    .map(|px| format!("{px:.1}px"))
                                                                                    .unwrap_or_default()
                                                                            }
                                                                        >
                                                                            {began_earlier.then(|| view! {
                                                                                <Icon
                                                                                    name=IconName::ChevronLeft
                                                                                    class="mh-epg-prog-cont"
                                                                                />
                                                                            })}
                                                                            <span class="mh-epg-prog-title">
                                                                                {prog.title.clone()}
                                                                            </span>
                                                                            <Icon
                                                                                name=IconName::ChevronRight
                                                                                class="mh-epg-prog-more"
                                                                            />
                                                                            {show_sub.then(|| view! {
                                                                                <span class="mh-epg-prog-sub">
                                                                                    {if is_live {
                                                                                        Some(view! {
                                                                                            <span class="mh-epg-badge mh-epg-badge--live">
                                                                                                <Dot tone="bad" />
                                                                                                "LIVE"
                                                                                            </span>
                                                                                        }.into_any())
                                                                                    } else if is_new {
                                                                                        Some(view! {
                                                                                            <span class="mh-epg-badge mh-epg-badge--new">
                                                                                                "NEW"
                                                                                            </span>
                                                                                        }.into_any())
                                                                                    } else {
                                                                                        None
                                                                                    }}
                                                                                    <span class="mh-epg-prog-seg">{sub_time}</span>
                                                                                    {meta_seg.map(|seg| view! {
                                                                                        <span class="mh-epg-prog-seg">{seg}</span>
                                                                                    })}
                                                                                </span>
                                                                            })}
                                                                        </span>
                                                                    </button>
                                                                })
                                                            })
                                                            .collect_view()}
                                                    </div>
                                                </div>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            </div>
                        </div>
                    }
                    .into_any()
                } else {
                    view! {
                        <div
                            id="mh-epg-mobile-list"
                            class="mh-epg-mobile"
                            role="region"
                            aria-label="Channel schedule cards"
                        >
                            {rows
                                .into_iter()
                                .zip(clocks)
                                .map(|(row, clock)| {
                                    // A card is drawn again when one of its programmes starts
                                    // or ends, not on every clock tick.
                                    let times = program_times(&row.channel.programs);
                                    let states = Memo::new(move |_| airing_states(clock.get(), &times));
                                    move || {
                                        // Read, not just tracked: a memo nobody reads never runs,
                                        // so it would not hear the clock either.
                                        let states = states.get();
                                        let row = row.clone();
                                        let ch = row.channel;
                                        let ch_meta = ChannelMeta::from_channel(&ch);
                                        let playable = is_safe_media_id(&ch.id);
                                        let watch_href = format!("/watch/{}", ch.id);
                                        let watch_id = ch.id.clone();
                                        let watch_aria = format!("Watch {}", ch.name);

                                        let (visible_programs, states) = ch
                                            .programs
                                            .into_iter()
                                            .zip(states)
                                            .filter(|(p, _)| {
                                                !row.filter_active
                                                    || row.matched_program_ids.iter().any(|id| id == &p.id)
                                            })
                                            .unzip();
                                        let (on_now, up_next, later) = card_slots(visible_programs, states);
                                        let has_any = on_now.is_some() || up_next.is_some() || !later.is_empty();

                                        view! {
                                            <article class="af-v2-card mh-epg-card">
                                                <header class="mh-epg-card-head">
                                                    <div class="mh-epg-card-ch">
                                                        <ChannelLogo
                                                            image_url=ch.image_url.clone()
                                                            name=ch.name.clone()
                                                            number=ch.number.clone()
                                                        />
                                                        <div class="mh-epg-card-ch-copy">
                                                            {ch.number.clone().map(|num| view! {
                                                                <span class="mh-epg-ch-num">{format!("CH {num}")}</span>
                                                            })}
                                                            <h2 class="mh-epg-card-ch-name">{ch.name.clone()}</h2>
                                                        </div>
                                                    </div>
                                                    {playable.then(|| {
                                                        let nav_href = watch_href.clone();
                                                        view! {
                                                            <a
                                                                class="af-v2-btn af-v2-btn--sm mh-epg-card-watch"
                                                                data-tone="accent"
                                                                href=watch_href
                                                                aria-label=watch_aria
                                                                on:click=move |ev| {
                                                                    if is_plain_primary_click(&ev) {
                                                                        ev.prevent_default();
                                                                        if is_safe_media_id(&watch_id) {
                                                                            ctx.navigate(&nav_href);
                                                                        }
                                                                    }
                                                                }
                                                            >
                                                                <Icon name=IconName::Play class="af-icon--sm" />
                                                                <span>"Watch"</span>
                                                            </a>
                                                        }
                                                    })}
                                                </header>

                                                {(!has_any).then(|| view! {
                                                    <p class="mh-epg-card-empty">
                                                        "Nothing listed for these hours."
                                                    </p>
                                                })}

                                                {on_now.map(|prog| {
                                                    let meta_click = ch_meta.clone();
                                                    let prog_click = prog.clone();
                                                    let btn_id = format!("epg-m-prog-{}-{}", ch_meta.id, prog.id);
                                                    let p_start = iso_to_ms(&prog.start_at).unwrap_or(0.0);
                                                    let p_end = iso_to_ms(&prog.end_at).unwrap_or(0.0);
                                                    let time_range = format!(
                                                        "{} – {}",
                                                        fmt_short_time(&prog.start_at),
                                                        fmt_short_time(&prog.end_at)
                                                    );
                                                    let end_iso = prog.end_at.clone();
                                                    let end_iso_bar = prog.end_at.clone();
                                                    let card_sub = [
                                                        prog.episode_title
                                                            .as_deref()
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty()),
                                                        prog.category
                                                            .as_deref()
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty()),
                                                    ]
                                                    .into_iter()
                                                    .flatten()
                                                    .collect::<Vec<_>>()
                                                    .join(" · ");

                                                    view! {
                                                        <button
                                                            id=btn_id
                                                            type="button"
                                                            class="mh-epg-card-now"
                                                            on:click=move |_| {
                                                                selected.set(Some(SelectedProgram {
                                                                    channel: meta_click.clone(),
                                                                    program: prog_click.clone(),
                                                                }));
                                                            }
                                                        >
                                                            <span class="mh-epg-card-slot-head">
                                                                <span class="mh-epg-card-kicker">
                                                                    <Dot tone="ok" />
                                                                    "On now"
                                                                </span>
                                                                {(prog.is_live || prog.is_new).then(|| view! {
                                                                    <span class="mh-epg-card-slot-badges">
                                                                        {if prog.is_live {
                                                                            view! { <Chip tone="bad" xs=true class="mh-epg-live-chip"><Dot tone="bad" />"LIVE"</Chip> }.into_any()
                                                                        } else {
                                                                            view! { <Chip tone="accent" xs=true>"NEW"</Chip> }.into_any()
                                                                        }}
                                                                    </span>
                                                                })}
                                                            </span>
                                                            <span class="mh-epg-card-title">{prog.title.clone()}</span>
                                                            {(!card_sub.is_empty()).then(|| view! {
                                                                <span class="mh-epg-card-sub">{card_sub}</span>
                                                            })}
                                                            <span class="mh-epg-card-time-row">
                                                                <span>{time_range}</span>
                                                                {move || {
                                                                    let _ = clock.get();
                                                                    fmt_remaining_time(&end_iso).map(|rem| view! {
                                                                        <span class="mh-epg-card-rem">{rem}</span>
                                                                    })
                                                                }}
                                                            </span>
                                                            {move || {
                                                                compute_airing_progress(clock.get(), p_start, p_end)
                                                                    .map(|pct| {
                                                                        let vtext = match fmt_remaining_time(&end_iso_bar) {
                                                                            Some(rem) => format!("{pct:.0}% complete, {rem}"),
                                                                            None => format!("{pct:.0}% complete"),
                                                                        };
                                                                        view! {
                                                                            <span
                                                                                class="af-v2-meter mh-epg-card-meter"
                                                                                role="progressbar"
                                                                                aria-label="Broadcast progress"
                                                                                aria-valuemin="0"
                                                                                aria-valuemax="100"
                                                                                aria-valuenow=format!("{pct:.0}")
                                                                                aria-valuetext=vtext
                                                                            >
                                                                                <span
                                                                                    class="af-v2-meter-fill"
                                                                                    style:width=format!("{pct:.1}%")
                                                                                ></span>
                                                                            </span>
                                                                        }
                                                                    })
                                                            }}
                                                        </button>
                                                    }
                                                })}

                                                {up_next.map(|prog| {
                                                    let meta_click = ch_meta.clone();
                                                    let prog_click = prog.clone();
                                                    let btn_id = format!("epg-m-prog-{}-{}", ch_meta.id, prog.id);
                                                    let start_t = fmt_short_time(&prog.start_at);
                                                    view! {
                                                        <button
                                                            id=btn_id
                                                            type="button"
                                                            class="mh-epg-card-row"
                                                            on:click=move |_| {
                                                                selected.set(Some(SelectedProgram {
                                                                    channel: meta_click.clone(),
                                                                    program: prog_click.clone(),
                                                                }));
                                                            }
                                                        >
                                                            <span class="mh-epg-card-row-time">
                                                                <span class="mh-epg-card-row-tag">"Up next"</span>
                                                                <span>{start_t}</span>
                                                            </span>
                                                            <span class="mh-epg-card-row-copy">
                                                                <span class="mh-epg-card-row-title">{prog.title.clone()}</span>
                                                                {prog.episode_title.clone().map(|ep| view! {
                                                                    <span class="mh-epg-card-row-sub">{ep}</span>
                                                                })}
                                                            </span>
                                                            <span class="mh-epg-card-row-tail">
                                                                {if prog.is_live {
                                                                    Some(view! { <Chip tone="bad" xs=true class="mh-epg-live-chip"><Dot tone="bad" />"LIVE"</Chip> }.into_any())
                                                                } else if prog.is_new {
                                                                    Some(view! { <Chip tone="accent" xs=true>"NEW"</Chip> }.into_any())
                                                                } else {
                                                                    None
                                                                }}
                                                                <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                                            </span>
                                                        </button>
                                                    }
                                                })}

                                                {(!later.is_empty()).then(|| {
                                                    let later_count = later.len();
                                                    view! {
                                                        <details class="mh-epg-card-later">
                                                            <summary class="mh-epg-card-later-summary">
                                                                <span>{format!("Later ({later_count})")}</span>
                                                                <Icon name=IconName::ChevronDown class="af-icon--sm" />
                                                            </summary>
                                                            <div class="mh-epg-card-later-list">
                                                                {later
                                                                    .into_iter()
                                                                    .map(|prog| {
                                                                        let meta_click = ch_meta.clone();
                                                                        let prog_click = prog.clone();
                                                                        let btn_id = format!("epg-m-prog-{}-{}", ch_meta.id, prog.id);
                                                                        let start_t = fmt_short_time(&prog.start_at);
                                                                        view! {
                                                                            <button
                                                                                id=btn_id
                                                                                type="button"
                                                                                class="mh-epg-card-row mh-epg-card-row--later"
                                                                                on:click=move |_| {
                                                                                    selected.set(Some(SelectedProgram {
                                                                                        channel: meta_click.clone(),
                                                                                        program: prog_click.clone(),
                                                                                    }));
                                                                                }
                                                                            >
                                                                                <span class="mh-epg-card-row-time">{start_t}</span>
                                                                                <span class="mh-epg-card-row-copy">
                                                                                    <span class="mh-epg-card-row-title">
                                                                                        {prog.title.clone()}
                                                                                    </span>
                                                                                </span>
                                                                                <span class="mh-epg-card-row-tail">
                                                                                    {if prog.is_live {
                                                                                        Some(view! { <Chip tone="bad" xs=true class="mh-epg-live-chip"><Dot tone="bad" />"LIVE"</Chip> }.into_any())
                                                                                    } else if prog.is_new {
                                                                                        Some(view! { <Chip tone="accent" xs=true>"NEW"</Chip> }.into_any())
                                                                                    } else {
                                                                                        None
                                                                                    }}
                                                                                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                                                                </span>
                                                                            </button>
                                                                        }
                                                                    })
                                                                    .collect_view()}
                                                            </div>
                                                        </details>
                                                    }
                                                })}
                                            </article>
                                        }
                                    }
                                })
                                .collect_view()}
                        </div>
                    }
                    .into_any()
                }
            }}

            <ProgramDetailModal selected=selected now_ms=now_ms />
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_program(id: &str, title: &str) -> EpgProgram {
        EpgProgram {
            id: id.to_string(),
            channel_id: "ch-1".to_string(),
            title: title.to_string(),
            episode_title: None,
            overview: Some("Sample broadcast".to_string()),
            start_at: "2026-12-13T02:00:00Z".to_string(),
            end_at: "2026-12-13T03:00:00Z".to_string(),
            is_live: false,
            is_new: false,
            is_movie: false,
            is_sports: false,
            is_news: false,
            is_kids: false,
            category: None,
            genres: Vec::new(),
            official_rating: Some("TV-PG".to_string()),
        }
    }

    #[test]
    fn now_copy_moves_after_the_line_while_there_is_room() {
        // 300px block, line 34px in: copy starts NOW_COPY_GAP_PX past the line's right edge.
        let (margin, max) = now_copy_offsets(34.0, 0.0, 300.0, 0.0);
        assert_eq!(max, None);
        let margin = margin.expect("copy moves after the line");
        assert!((BLOCK_COPY_INSET_PX + margin - (34.0 + 1.0 + NOW_COPY_GAP_PX)).abs() < 1e-9);
    }

    #[test]
    fn now_copy_text_keeps_its_place_behind_a_hanging_chevron() {
        // The gutter opens the copy box earlier; the text lands where it would
        // without one, so titles in the first column share one left edge.
        let (plain, _) = now_copy_offsets(34.0, 0.0, 300.0, 0.0);
        let (hung, _) = now_copy_offsets(34.0, 0.0, 300.0, CONT_GUTTER_PX);
        let plain = plain.expect("copy moves after the line");
        let hung = hung.expect("copy moves after the line");
        assert!((hung + CONT_GUTTER_PX - plain).abs() < 1e-9);
        // Before the line the box keeps its width; the gutter comes out of the text.
        let (_, max) = now_copy_offsets(120.0, 0.0, 147.0, CONT_GUTTER_PX);
        let max = max.expect("copy ends before the line");
        assert!(BLOCK_COPY_INSET_PX + max <= 120.0 - 1.0 - NOW_COPY_GAP_PX + 1e-9);
    }

    #[test]
    fn now_copy_stays_before_the_line_when_the_block_is_nearly_over() {
        // 147px block, line 120px in: only the elapsed part has room.
        let (margin, max) = now_copy_offsets(120.0, 0.0, 147.0, 0.0);
        assert_eq!(margin, None);
        let max = max.expect("copy ends before the line");
        assert!(BLOCK_COPY_INSET_PX + max <= 120.0 - 1.0 - NOW_COPY_GAP_PX + 1e-9);
    }

    #[test]
    fn now_copy_is_untouched_when_the_line_is_on_the_border() {
        assert_eq!(now_copy_offsets(0.5, 0.0, 147.0, 0.0), (None, None));
        assert_eq!(now_copy_offsets(200.0, 0.0, 147.0, 0.0), (None, None));
    }

    #[test]
    fn block_geometry_clamps_partially_overlapping_programs() {
        let win_start = 1_000_000.0 * 60.0;
        let win_end = win_start + 6.0 * 3_600_000.0;

        let geom = compute_block_geometry(
            win_start,
            win_end,
            win_start - 30.0 * 60_000.0,
            win_start + 60.0 * 60_000.0,
        )
        .expect("overlapping program produces geometry");

        assert_eq!(geom.left_px, EDGE_INSET_PX);
        assert_eq!(
            geom.width_px,
            60.0 * PX_PER_MINUTE - EDGE_INSET_PX - BLOCK_GAP_PX / 2.0
        );
        assert!(geom.clipped_left);
        assert!(!geom.clipped_right);

        // Later blocks split the gutter with their neighbours as before.
        let later = compute_block_geometry(
            win_start,
            win_end,
            win_start + 30.0 * 60_000.0,
            win_start + 60.0 * 60_000.0,
        )
        .expect("later program produces geometry");
        assert_eq!(later.left_px, 30.0 * PX_PER_MINUTE + BLOCK_GAP_PX / 2.0);
        assert_eq!(later.width_px, 30.0 * PX_PER_MINUTE - BLOCK_GAP_PX);
        assert!(!later.clipped_left);

        // A block starting with the window stands as far inside it, but keeps
        // its rounded corners: only one that began earlier squares that edge.
        let at_edge =
            compute_block_geometry(win_start, win_end, win_start, win_start + 30.0 * 60_000.0)
                .expect("program on the start edge produces geometry");
        assert_eq!(at_edge.left_px, EDGE_INSET_PX);
        assert!(!at_edge.clipped_left);

        assert!(
            compute_block_geometry(win_start, win_end, win_end, win_end + 30.0 * 60_000.0)
                .is_none()
        );
    }

    #[test]
    fn category_and_search_filters_match_expected_channels() {
        let mut live_sports = sample_program("p1", "NBA Playoffs");
        live_sports.is_live = true;
        live_sports.is_sports = true;
        live_sports.category = Some("Sports".to_string());

        let mut movie = sample_program("p2", "Dune: Part Two");
        movie.is_movie = true;
        movie.is_new = true;
        movie.category = Some("Movies".to_string());

        let channels = vec![
            EpgChannel {
                id: "ch-espn".to_string(),
                name: "ESPN HD".to_string(),
                number: Some("206".to_string()),
                image_url: None,
                tags: vec!["National Sports".to_string()],
                programs: vec![live_sports],
            },
            EpgChannel {
                id: "ch-cine".to_string(),
                name: "Cinema Prime".to_string(),
                number: Some("12.1".to_string()),
                image_url: None,
                tags: vec!["Movies".to_string()],
                programs: vec![movie],
            },
        ];

        let sports_only = filter_channels(&channels, EpgCategory::Sports, "");
        assert_eq!(sports_only.len(), 1);
        assert_eq!(sports_only[0].channel.id, "ch-espn");

        let dune_search = filter_channels(&channels, EpgCategory::All, "dune");
        assert_eq!(dune_search.len(), 1);
        assert_eq!(dune_search[0].channel.id, "ch-cine");
        assert_eq!(dune_search[0].matched_program_ids, vec!["p2"]);

        let ch_num_search = filter_channels(&channels, EpgCategory::All, "206");
        assert_eq!(ch_num_search.len(), 1);
        assert_eq!(ch_num_search[0].channel.id, "ch-espn");
    }

    #[test]
    fn sports_filter_includes_tagged_channels_and_secondary_sports_genres() {
        // Sports channel whose EPG source emits zero XMLTV <category> tags (like ESPN HD / FS1).
        let untagged_show = sample_program("p-espn-1", "SportsCenter");
        let lakers_game = sample_program("p-lakers-1", "NBA Basketball: Pelicans at Lakers");

        // Program whose first genre is "Series" and secondary genre is "Sports talk".
        let mut secondary_genre = sample_program("p-ca-1", "Postgame Live");
        secondary_genre.category = Some("Series".to_string());
        secondary_genre.genres = vec!["Series".to_string(), "Sports talk".to_string()];

        // F1 TV program categorized only as "Auto racing".
        let mut f1 = sample_program("p-f1-1", "Formula 1 Grand Prix");
        f1.category = Some("Auto racing".to_string());
        f1.genres = vec!["Auto racing".to_string()];

        // Local TV channel airing one NBA game and one local newscast.
        let mut local_nba = sample_program("p-nbc-nba", "NBA Basketball");
        local_nba.is_sports = true;
        local_nba.category = Some("Sports".to_string());
        local_nba.genres = vec!["Sports".to_string(), "Basketball".to_string()];
        let mut local_news = sample_program("p-nbc-news", "NBC 5 News");
        local_news.is_news = true;
        local_news.category = Some("News".to_string());

        // Entertainment channel with non-sports shows.
        let mut drama = sample_program("p-ent-1", "Evening Drama");
        drama.category = Some("Drama".to_string());

        let channels = vec![
            EpgChannel {
                id: "ch-espn".to_string(),
                name: "US: ESPN HD".to_string(),
                number: Some("136".to_string()),
                image_url: None,
                tags: vec!["National Sports".to_string()],
                programs: vec![untagged_show],
            },
            EpgChannel {
                id: "ch-lakers".to_string(),
                name: "US: Spectrum Sportsnet Lakers".to_string(),
                number: Some("130".to_string()),
                image_url: None,
                tags: vec!["Regional Sports".to_string()],
                programs: vec![lakers_game],
            },
            EpgChannel {
                id: "ch-empty-sports".to_string(),
                name: "US: Overflow Sports".to_string(),
                number: Some("199".to_string()),
                image_url: None,
                tags: vec!["National Sports".to_string()],
                programs: Vec::new(),
            },
            EpgChannel {
                id: "ch-f1".to_string(),
                name: "F1 TV".to_string(),
                number: Some("159".to_string()),
                image_url: None,
                tags: Vec::new(),
                programs: vec![f1],
            },
            EpgChannel {
                id: "ch-ca".to_string(),
                name: "CA Network".to_string(),
                number: Some("122".to_string()),
                image_url: None,
                tags: Vec::new(),
                programs: vec![secondary_genre],
            },
            EpgChannel {
                id: "ch-espnews".to_string(),
                name: "ESPNews".to_string(),
                number: Some("139".to_string()),
                image_url: None,
                tags: vec!["National Sports".to_string()],
                programs: vec![sample_program("p-espnews", "Morning Desk")],
            },
            EpgChannel {
                id: "ch-nbc".to_string(),
                name: "NBC 5 Chicago".to_string(),
                number: Some("2".to_string()),
                image_url: None,
                tags: vec!["Local TV".to_string()],
                programs: vec![local_news, local_nba],
            },
            EpgChannel {
                id: "ch-ent".to_string(),
                name: "Prestige Drama".to_string(),
                number: Some("108".to_string()),
                image_url: None,
                tags: vec!["Entertainment".to_string()],
                programs: vec![drama],
            },
        ];

        let sports = filter_channels(&channels, EpgCategory::Sports, "");
        let sports_ids: Vec<&str> = sports.iter().map(|r| r.channel.id.as_str()).collect();
        assert_eq!(
            sports_ids,
            vec![
                "ch-espn",
                "ch-lakers",
                "ch-empty-sports",
                "ch-f1",
                "ch-ca",
                "ch-espnews",
                "ch-nbc",
            ]
        );

        // Tagless sports channel shows its programs normally (not dimmed on desktop or empty on mobile).
        let espn_row = sports.iter().find(|r| r.channel.id == "ch-espn").unwrap();
        assert!(!espn_row.filter_active);

        // Local TV channel still highlights only the sports program and dims Local News.
        let nbc_row = sports.iter().find(|r| r.channel.id == "ch-nbc").unwrap();
        assert!(nbc_row.filter_active);
        assert_eq!(nbc_row.matched_program_ids, vec!["p-nbc-nba"]);

        // Combined Sports + search query works on both channel name and program titles on tagless channels.
        let sports_espn = filter_channels(&channels, EpgCategory::Sports, "espn");
        let espn_search_ids: Vec<&str> =
            sports_espn.iter().map(|r| r.channel.id.as_str()).collect();
        assert_eq!(espn_search_ids, vec!["ch-espn", "ch-espnews"]);
        assert!(!sports_espn[0].filter_active);

        let sports_pelicans = filter_channels(&channels, EpgCategory::Sports, "pelicans");
        assert_eq!(sports_pelicans.len(), 1);
        assert_eq!(sports_pelicans[0].channel.id, "ch-lakers");
        assert!(sports_pelicans[0].filter_active);
        assert_eq!(sports_pelicans[0].matched_program_ids, vec!["p-lakers-1"]);

        // Text search also matches channel tags ("regional sports") and secondary program genres ("sports talk").
        let regional = filter_channels(&channels, EpgCategory::All, "regional sports");
        assert_eq!(regional.len(), 1);
        assert_eq!(regional[0].channel.id, "ch-lakers");

        let talk = filter_channels(&channels, EpgCategory::All, "sports talk");
        assert_eq!(talk.len(), 1);
        assert_eq!(talk[0].channel.id, "ch-ca");

        // ESPNews must not leak into News, and Live stays program-only.
        let news = filter_channels(&channels, EpgCategory::News, "");
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].channel.id, "ch-nbc");
        assert!(filter_channels(&channels, EpgCategory::Live, "").is_empty());
    }

    #[test]
    fn the_channel_at_the_top_is_found_among_rows_of_any_height() {
        let bottoms = [100.0, 180.0, 400.0, 430.0, 700.0];
        let find = |top: f64| first_row_below(5, top, |i| bottoms[i as usize]);
        assert_eq!(find(-50.0), Some(0));
        assert_eq!(find(99.0), Some(0));
        assert_eq!(
            find(100.0),
            Some(1),
            "a row that ends at the edge is out of view"
        );
        assert_eq!(find(399.0), Some(2));
        assert_eq!(find(650.0), Some(4));
        assert_eq!(find(700.0), None);
        assert_eq!(first_row_below(0, 0.0, |_| unreachable!()), None);
    }

    #[test]
    fn the_stylesheet_switches_layouts_at_the_same_width() {
        let css = include_str!("../../../../styles/mchub.css");
        let hides_timetable = css
            .split(&format!("@media {PHONE_LAYOUT_QUERY} {{"))
            .skip(1)
            .filter_map(|block| block.split("\n@media").next())
            .any(|rules| rules.contains(".mh-epg-desktop {\n    display: none;"));
        assert!(
            hides_timetable,
            "the page must draw the layout the stylesheet shows"
        );
    }

    /// A channel with a gap (20:00 to 20:30) and two programmes that overlap
    /// (21:00 to 21:30), in minutes from 19:00.
    fn untidy_times() -> Vec<Option<(f64, f64)>> {
        vec![
            Some((0.0, 60.0)),
            Some((90.0, 150.0)),
            Some((120.0, 180.0)),
            None,
            Some((180.0, 210.0)),
        ]
    }

    /// One letter per programme: upcoming, now, ended, or - without times.
    fn states_at(now: f64) -> String {
        airing_states(now, &untidy_times())
            .into_iter()
            .map(|state| match state {
                Some(Airing::Upcoming) => 'u',
                Some(Airing::OnNow) => 'n',
                Some(Airing::Ended) => 'e',
                None => '-',
            })
            .collect()
    }

    #[test]
    fn programmes_start_and_end_on_the_minute() {
        assert_eq!(states_at(-1.0), "uuu-u");
        assert_eq!(states_at(0.0), "nuu-u", "on from its first moment");
        assert_eq!(states_at(59.9), "nuu-u");
        // One ends as the next starts: both change on the same tick.
        assert_eq!(states_at(179.9), "een-u");
        assert_eq!(states_at(180.0), "eee-n");
        assert_eq!(states_at(210.0), "eee-e", "nothing follows the last one");
    }

    #[test]
    fn a_gap_has_nothing_on_and_an_overlap_has_two() {
        assert_eq!(states_at(60.0), "euu-u");
        assert_eq!(states_at(89.9), "euu-u");
        assert_eq!(states_at(90.0), "enu-u");
        assert_eq!(states_at(120.0), "enn-u");
        assert_eq!(states_at(150.0), "een-u");
    }

    #[test]
    fn a_clock_that_jumps_gets_every_programme_right() {
        // Asleep from the first programme to the last: those between never aired.
        assert_eq!(states_at(30.0), "nuu-u");
        assert_eq!(states_at(200.0), "eee-n");
        // From one gap past others: nothing is on either time, yet all changed.
        let gaps = [Some((10.0, 20.0)), Some((30.0, 40.0)), Some((50.0, 60.0))];
        let (before, after) = (airing_states(25.0, &gaps), airing_states(45.0, &gaps));
        assert!(!before.contains(&Some(Airing::OnNow)) && !after.contains(&Some(Airing::OnNow)));
        assert_ne!(before, after, "the phone card's \"Up next\" has to move on");
        // And back, when the device's clock is corrected.
        assert_eq!(airing_states(25.0, &gaps), before);
    }

    #[test]
    fn a_phone_card_moves_on_as_programmes_start_and_end() {
        // Minutes from 19:00: a gap from 60 to 90 and from 180 to 210, b and c overlap.
        let times = [
            Some((0.0, 60.0)),
            Some((90.0, 150.0)),
            Some((120.0, 180.0)),
            Some((210.0, 240.0)),
        ];
        let shown = |now: f64| {
            let programs = ["a", "b", "c", "d"].map(|id| sample_program(id, id));
            let (on_now, up_next, later) =
                card_slots(programs.to_vec(), airing_states(now, &times));
            let id = |p: Option<EpgProgram>| p.map_or("-".to_string(), |p| p.id);
            let later: String = later.into_iter().map(|p| p.id).collect();
            format!("{} {} {later}", id(on_now), id(up_next))
        };
        assert_eq!(shown(30.0), "a b cd");
        assert_eq!(shown(70.0), "- b cd", "a gap");
        assert_eq!(shown(90.0), "b c d");
        assert_eq!(shown(120.0), "b d ", "c is on as well, so it is not next");
        assert_eq!(shown(160.0), "c d ");
        assert_eq!(shown(190.0), "- d ", "from one gap straight to another");
        assert_eq!(shown(270.0), "- a ", "all over: the first one stands in");
    }

    #[test]
    fn a_block_says_whether_it_is_on_now_or_over() {
        let label = |airing| {
            build_program_aria_label(
                "Harbor Watch",
                Some("S01E02"),
                "Metro One",
                "20:00–21:00",
                false,
                true,
                airing,
            )
        };
        let plain = "Harbor Watch, S01E02, on Metro One, 20:00–21:00";
        assert_eq!(label(Airing::Upcoming), format!("{plain}, New"));
        assert_eq!(label(Airing::OnNow), format!("{plain}, On now, New"));
        assert_eq!(label(Airing::Ended), format!("{plain}, Ended, New"));
    }

    #[test]
    fn airing_progress_bounds_correctly() {
        assert_eq!(compute_airing_progress(100.0, 200.0, 300.0), None);
        assert_eq!(compute_airing_progress(300.0, 200.0, 300.0), None);
        assert_eq!(compute_airing_progress(250.0, 200.0, 300.0), Some(50.0));
    }

    #[test]
    fn now_pill_steps_tick_labels_aside_only_where_they_meet() {
        let width = 1800.0;
        // Three minutes into the window the flag pill covers the first label.
        assert!(tick_label_under_now_pill(
            0.0,
            false,
            3.0 * PX_PER_MINUTE,
            width
        ));
        // A quarter past, the centred pill sits between two labels.
        assert!(!tick_label_under_now_pill(0.0, false, SLOT_PX / 2.0, width));
        assert!(!tick_label_under_now_pill(
            SLOT_PX,
            false,
            SLOT_PX / 2.0,
            width
        ));
        // Just before the next half hour it reaches that tick's label.
        assert!(tick_label_under_now_pill(
            SLOT_PX,
            false,
            SLOT_PX - 10.0,
            width
        ));
        // A day badge widens the label it belongs to.
        assert!(!tick_label_under_now_pill(
            SLOT_PX,
            false,
            SLOT_PX + 100.0,
            width
        ));
        assert!(tick_label_under_now_pill(
            SLOT_PX,
            true,
            SLOT_PX + 100.0,
            width
        ));
    }

    #[test]
    fn tick_line_gives_way_only_where_the_now_guide_meets_it() {
        assert!(tick_line_under_now(0.0, 0.4));
        assert!(tick_line_under_now(SLOT_PX, SLOT_PX - 2.0));
        assert!(!tick_line_under_now(0.0, 18.0));
        assert!(!tick_line_under_now(SLOT_PX, SLOT_PX + 6.0));
    }

    #[test]
    fn now_guide_stands_in_for_the_divider_only_at_the_window_start() {
        assert_eq!(now_guide_draw_px(0.0, false), (1.0, true));
        assert_eq!(now_guide_draw_px(0.6, false), (1.0, true));
        assert_eq!(now_guide_draw_px(1.0, false), (1.0, false));
        assert_eq!(now_guide_draw_px(42.0, false), (42.0, false));
        // Scrolled sideways, the guide is under the channel column: the divider stays.
        assert_eq!(now_guide_draw_px(0.0, true), (0.0, false));
    }
}
