//! `/epg`: Live TV Electronic Program Guide timetable & mobile channel agenda.

use gloo_timers::callback::Interval;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    is_safe_media_id, EpgChannel, EpgGuideResponse, EpgProgram, EPG_ALLOWED_BUCKETS,
    EPG_DEFAULT_HOURS,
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

const PX_PER_MINUTE: f64 = 5.0;
const SLOT_MINUTES: f64 = 30.0;
const SLOT_PX: f64 = SLOT_MINUTES * PX_PER_MINUTE;
const MIN_BLOCK_PX: f64 = 28.0;
const BLOCK_GAP_PX: f64 = 3.0;
const CLOCK_TICK_MS: u32 = 30_000;
const GRID_SCROLL_ID: &str = "mh-epg-grid-scroll";
const DETAIL_CLOSE_ID: &str = "epg-detail-close";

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

    fn matches(self, prog: &EpgProgram) -> bool {
        let cat = prog.category.as_deref().unwrap_or("").trim();
        match self {
            EpgCategory::All => true,
            EpgCategory::Live => prog.is_live,
            EpgCategory::New => prog.is_new,
            EpgCategory::Movies => {
                prog.is_movie
                    || cat.eq_ignore_ascii_case("movie")
                    || cat.eq_ignore_ascii_case("movies")
                    || cat.eq_ignore_ascii_case("film")
            }
            EpgCategory::Sports => {
                prog.is_sports
                    || cat.eq_ignore_ascii_case("sport")
                    || cat.eq_ignore_ascii_case("sports")
            }
            EpgCategory::News => prog.is_news || cat.eq_ignore_ascii_case("news"),
            EpgCategory::Kids => {
                prog.is_kids
                    || cat.eq_ignore_ascii_case("kids")
                    || cat.eq_ignore_ascii_case("children")
                    || cat.eq_ignore_ascii_case("family")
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
    clipped_left: bool,
    clipped_right: bool,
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

#[allow(clippy::too_many_arguments)]
fn build_program_aria_label(
    title: &str,
    episode: Option<&str>,
    channel_name: &str,
    time_span: &str,
    is_live: bool,
    is_new: bool,
    now_ms: f64,
    start_ms: f64,
    end_ms: f64,
) -> String {
    let mut parts = Vec::new();
    match episode.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ep) => parts.push(format!("{title}, {ep}")),
        None => parts.push(title.to_string()),
    }
    parts.push(format!("on {channel_name}"));
    parts.push(time_span.to_string());
    if now_ms >= start_ms && now_ms < end_ms {
        parts.push("On now".to_string());
    } else if now_ms >= end_ms {
        parts.push("Ended".to_string());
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
    prog.title.to_ascii_lowercase().contains(needle)
        || prog
            .episode_title
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains(needle))
        || prog
            .category
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains(needle))
        || prog
            .overview
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains(needle))
}

fn channel_matches_query(ch: &EpgChannel, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    ch.name.to_ascii_lowercase().contains(needle)
        || ch
            .number
            .as_deref()
            .is_some_and(|n| n.to_ascii_lowercase().contains(needle))
}

fn filter_channels(
    channels: &[EpgChannel],
    cat: EpgCategory,
    raw_query: &str,
) -> Vec<FilteredChannel> {
    let needle = raw_query.trim().to_ascii_lowercase();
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
        let ch_matched = has_query && channel_matches_query(ch, &needle);
        let matched_ids: Vec<String> = ch
            .programs
            .iter()
            .filter(|p| {
                let cat_ok = cat.matches(p);
                if !cat_ok {
                    return false;
                }
                if !has_query {
                    return true;
                }
                ch_matched || program_matches_query(p, &needle)
            })
            .map(|p| p.id.clone())
            .collect();

        if !matched_ids.is_empty() {
            let show_all_as_normal =
                !has_cat && ch_matched && ch.programs.len() == matched_ids.len();
            out.push(FilteredChannel {
                channel: ch.clone(),
                filter_active: !show_all_as_normal,
                matched_program_ids: matched_ids,
            });
        } else if !has_cat && ch_matched {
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
    let left_px = ((vis_start - window_start_ms) / 60_000.0) * PX_PER_MINUTE;
    let raw_width_px = ((vis_end - vis_start) / 60_000.0) * PX_PER_MINUTE;
    let width_px = (raw_width_px - BLOCK_GAP_PX).max(MIN_BLOCK_PX);
    Some(BlockGeometry {
        left_px,
        width_px,
        clipped_left: prog_start_ms < window_start_ms,
        clipped_right: prog_end_ms > window_end_ms,
    })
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
    let agenda_epoch = RwSignal::new(0u64);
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

    let jump_to_now = move |_| {
        let now = js_sys::Date::now();
        now_ms.set(now);
        agenda_epoch.update(|n| *n = n.wrapping_add(1));
        if let Some(ref g) = guide.get_untracked() {
            if let (Some(ws), Some(we)) = (iso_to_ms(&g.window_start), iso_to_ms(&g.window_end)) {
                scroll_grid_to_now(ws, we, now);
            }
        }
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

    // Derived signature of currently airing program IDs per channel so mobile cards
    // roll over cleanly when a show starts/ends without rebuilding on every 30s clock tick.
    let active_airing_key = Memo::new(move |_| {
        let now = now_ms.get();
        filtered_channels.with(|rows| {
            rows.iter()
                .map(|row| {
                    let airing_id = row
                        .channel
                        .programs
                        .iter()
                        .find(|p| {
                            matches!(
                                (iso_to_ms(&p.start_at), iso_to_ms(&p.end_at)),
                                (Some(s), Some(e)) if now >= s && now < e
                            )
                        })
                        .map(|p| p.id.clone());
                    (row.channel.id.clone(), airing_id)
                })
                .collect::<Vec<_>>()
        })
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
                                        {g.demo_mode.then(|| view! {
                                            <Chip tone="accent" xs=true>"Demo guide"</Chip>
                                        })}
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
                                    </div>
                                }
                            })
                        })
                    }}
                </div>

                <div class="af-v2-page-actions mh-epg-head-actions">
                    <button
                        type="button"
                        class="af-v2-btn"
                        data-tone="accent"
                        on:click=jump_to_now
                    >
                        <Icon name=IconName::Clock class="af-icon--sm" />
                        <span>"Jump to now"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn mh-epg-refresh-btn"
                        data-variant="ghost"
                        disabled=move || refreshing.get()
                        on:click=move |_| fetch_guide(hours.get_untracked(), true)
                    >
                        <span class=move || if refreshing.get() { "mh-icon-spin" } else { "" }>
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        </span>
                        <span>"Refresh"</span>
                    </button>
                </div>
            </header>

            <div class="af-v2-panel mh-epg-toolbar" role="region" aria-label="TV guide controls">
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

                let rows_desktop = rows.clone();
                let rows_mobile = rows;

                view! {
                    <>
                        <div class="af-v2-panel mh-epg-desktop" role="region" aria-label="TV timetable">
                            <div id=GRID_SCROLL_ID class="mh-epg-grid-scroll af-v2-scroll">
                                <div class="mh-epg-grid-inner">
                                    <div class="mh-epg-ruler-row">
                                        <div class="mh-epg-corner">
                                            <span class="mh-epg-corner-label">"Channels"</span>
                                            <span class="mh-epg-corner-count">{rows_desktop.len()}</span>
                                        </div>
                                        <div
                                            class="mh-epg-ruler-track"
                                            style:width=format!("{timeline_width_px:.0}px")
                                        >
                                            {ticks
                                                .into_iter()
                                                .map(|(left_px, clock, day_badge)| {
                                                    view! {
                                                        <div
                                                            class="mh-epg-tick"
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
                                                    let left_px = (((now - window_start_ms) / 60_000.0) * PX_PER_MINUTE).max(22.0);
                                                    Some(view! {
                                                        <div
                                                            class="mh-epg-now-pill"
                                                            style:left=format!("{left_px:.1}px")
                                                            aria-hidden="true"
                                                        >
                                                            "Now"
                                                        </div>
                                                    })
                                                } else {
                                                    None
                                                }
                                            }}
                                        </div>
                                    </div>

                                    {rows_desktop
                                        .into_iter()
                                        .map(|row| {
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
                                                            .filter_map(|prog| {
                                                                let p_start = iso_to_ms(&prog.start_at)?;
                                                                let p_end = iso_to_ms(&prog.end_at)?;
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
                                                                let sub_copy = prog
                                                                    .episode_title
                                                                    .as_deref()
                                                                    .map(str::trim)
                                                                    .filter(|s| !s.is_empty())
                                                                    .map(|ep| format!("{time_span} · {ep}"))
                                                                    .unwrap_or_else(|| {
                                                                        match prog.category.as_deref() {
                                                                            Some(cat) if !cat.is_empty() => {
                                                                                format!("{time_span} · {cat}")
                                                                            }
                                                                            _ => time_span.clone(),
                                                                        }
                                                                    });
                                                                let show_badge = geom.width_px >= 200.0 && (prog.is_live || prog.is_new);
                                                                let show_sub = geom.width_px >= 90.0;
                                                                let aria_title = prog.title.clone();
                                                                let aria_ep = prog.episode_title.clone();
                                                                let aria_ch = ch_meta.name.clone();
                                                                let aria_time = time_span.clone();
                                                                let is_live = prog.is_live;
                                                                let is_new = prog.is_new;

                                                                Some(view! {
                                                                    <button
                                                                        id=btn_id
                                                                        type="button"
                                                                        class=move || {
                                                                            let now = now_ms.get();
                                                                            let airing = now >= p_start && now < p_end;
                                                                            let past = now >= p_end;
                                                                            let mut cls = String::from("mh-epg-prog");
                                                                            if airing {
                                                                                cls.push_str(" mh-epg-prog--airing");
                                                                            } else if past {
                                                                                cls.push_str(" mh-epg-prog--past");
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
                                                                                now_ms.get(),
                                                                                p_start,
                                                                                p_end,
                                                                            )
                                                                        }
                                                                        on:click=move |_| {
                                                                            selected.set(Some(SelectedProgram {
                                                                                channel: meta_for_click.clone(),
                                                                                program: prog_for_click.clone(),
                                                                            }));
                                                                        }
                                                                    >
                                                                        <span class="mh-epg-prog-content">
                                                                            <span class="mh-epg-prog-top">
                                                                                <span class="mh-epg-prog-title">
                                                                                    {prog.title.clone()}
                                                                                </span>
                                                                                {show_badge.then(|| view! {
                                                                                    <span class="mh-epg-prog-badges">
                                                                                        {if is_live {
                                                                                            view! {
                                                                                                <span class="mh-epg-badge mh-epg-badge--live">
                                                                                                    <Dot tone="bad" />
                                                                                                    "LIVE"
                                                                                                </span>
                                                                                            }.into_any()
                                                                                        } else {
                                                                                            view! {
                                                                                                <span class="mh-epg-badge mh-epg-badge--new">
                                                                                                    "NEW"
                                                                                                </span>
                                                                                            }.into_any()
                                                                                        }}
                                                                                    </span>
                                                                                })}
                                                                            </span>
                                                                            {show_sub.then(|| view! {
                                                                                <span class="mh-epg-prog-sub">{sub_copy}</span>
                                                                            })}
                                                                        </span>
                                                                        {move || {
                                                                            compute_airing_progress(now_ms.get(), p_start, p_end)
                                                                                .map(|pct| view! {
                                                                                    <span
                                                                                        class="mh-epg-prog-bar"
                                                                                        aria-hidden="true"
                                                                                    >
                                                                                        <span
                                                                                            class="mh-epg-prog-bar-fill"
                                                                                            style:width=format!("{pct:.1}%")
                                                                                        ></span>
                                                                                    </span>
                                                                                })
                                                                        }}
                                                                    </button>
                                                                })
                                                            })
                                                            .collect_view()}

                                                        {move || {
                                                            let now = now_ms.get();
                                                            if now >= window_start_ms && now <= window_end_ms {
                                                                let left_px = ((now - window_start_ms) / 60_000.0) * PX_PER_MINUTE;
                                                                Some(view! {
                                                                    <span
                                                                        class="mh-epg-now-line"
                                                                        style:left=format!("{left_px:.1}px")
                                                                        aria-hidden="true"
                                                                    ></span>
                                                                })
                                                            } else {
                                                                None
                                                            }
                                                        }}
                                                    </div>
                                                </div>
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            </div>
                        </div>

                        <div
                            id="mh-epg-mobile-list"
                            class="mh-epg-mobile"
                            role="region"
                            aria-label="Channel schedule cards"
                        >
                            {move || {
                                let _ = agenda_epoch.get();
                                let _ = active_airing_key.get();
                                let now = now_ms.get_untracked();
                                rows_mobile
                                    .clone()
                                    .into_iter()
                                    .map(|row| {
                                        let ch = row.channel;
                                        let ch_meta = ChannelMeta::from_channel(&ch);
                                        let playable = is_safe_media_id(&ch.id);
                                        let watch_href = format!("/watch/{}", ch.id);
                                        let watch_id = ch.id.clone();
                                        let watch_aria = format!("Watch {}", ch.name);

                                        let visible_programs: Vec<EpgProgram> = if row.filter_active {
                                            ch.programs
                                                .into_iter()
                                                .filter(|p| row.matched_program_ids.iter().any(|id| id == &p.id))
                                                .collect()
                                        } else {
                                            ch.programs
                                        };

                                        let mut on_now: Option<EpgProgram> = None;
                                        let mut upcoming: Vec<EpgProgram> = Vec::new();
                                        let mut fallback_past: Vec<EpgProgram> = Vec::new();

                                        for prog in visible_programs {
                                            match (iso_to_ms(&prog.start_at), iso_to_ms(&prog.end_at)) {
                                                (Some(s), Some(e)) if now >= s && now < e && on_now.is_none() => {
                                                    on_now = Some(prog);
                                                }
                                                (Some(s), _) if s >= now => upcoming.push(prog),
                                                _ => fallback_past.push(prog),
                                            }
                                        }

                                        let up_next = if !upcoming.is_empty() {
                                            Some(upcoming.remove(0))
                                        } else if on_now.is_none() && !fallback_past.is_empty() {
                                            Some(fallback_past.remove(0))
                                        } else {
                                            None
                                        };
                                        let later = upcoming;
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
                                                                class="af-v2-btn-primary af-v2-btn-primary--sm mh-epg-card-watch"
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
                                                                            view! { <Chip tone="bad" xs=true>"LIVE"</Chip> }.into_any()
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
                                                                    let _ = now_ms.get();
                                                                    fmt_remaining_time(&end_iso).map(|rem| view! {
                                                                        <span class="mh-epg-card-rem">{rem}</span>
                                                                    })
                                                                }}
                                                            </span>
                                                            {move || {
                                                                compute_airing_progress(now_ms.get(), p_start, p_end)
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
                                                                    Some(view! { <Chip tone="bad" xs=true>"LIVE"</Chip> }.into_any())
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
                                                                                        Some(view! { <Chip tone="bad" xs=true>"LIVE"</Chip> }.into_any())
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
                                    })
                                    .collect_view()
                            }}
                        </div>
                    </>
                }
                .into_any()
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
            official_rating: Some("TV-PG".to_string()),
        }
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

        assert_eq!(geom.left_px, 0.0);
        assert_eq!(geom.width_px, 60.0 * PX_PER_MINUTE - BLOCK_GAP_PX);
        assert!(geom.clipped_left);
        assert!(!geom.clipped_right);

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
                programs: vec![live_sports],
            },
            EpgChannel {
                id: "ch-cine".to_string(),
                name: "Cinema Prime".to_string(),
                number: Some("12.1".to_string()),
                image_url: None,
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
    fn airing_progress_bounds_correctly() {
        assert_eq!(compute_airing_progress(100.0, 200.0, 300.0), None);
        assert_eq!(compute_airing_progress(300.0, 200.0, 300.0), None);
        assert_eq!(compute_airing_progress(250.0, 200.0, 300.0), Some(50.0));
    }
}
