use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MediaHomeResponse, MediaItem, MediaKind, MediaSearchResponse, SyncedDraft, UpcomingDrop,
    WsServerEvent,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_get, clean_display_name, encode_uri_component, fmt_remaining_time, fmt_short_time,
    fmt_upcoming_date, format_runtime,
};
use crate::components::{Callout, Chip, Dot, EmptyState, KpiTile, PosterThumb};
use crate::icons::{Icon, IconName};
use crate::{read_storage, save_storage};

fn time_of_day_greeting() -> &'static str {
    let hour = js_sys::Date::new_0().get_hours();
    if hour < 12 {
        "Good morning"
    } else if hour < 17 {
        "Good afternoon"
    } else {
        "Good evening"
    }
}

fn first_name_token(full: &str) -> String {
    full.split_whitespace()
        .next()
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "there".to_string())
}

fn scroll_rail_by(rail_id: &str, direction: f64) {
    let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(rail_id))
    else {
        return;
    };
    let step = ((f64::from(el.client_width()) * 0.8).max(240.0) * direction).round() as i32;
    el.set_scroll_left(el.scroll_left().saturating_add(step));
}

/// Keeps a shelf's arrow state in sync with its rail: `can_prev` / `can_next`
/// say whether there is anything to scroll to in that direction. Re-measured
/// when the rail scrolls or its box resizes (window resize, sidebar collapse).
pub(crate) fn watch_rail_overflow(
    rail_id: &'static str,
    can_prev: RwSignal<bool>,
    can_next: RwSignal<bool>,
) {
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::JsCast;

    struct RailWatch {
        el: web_sys::Element,
        observer: web_sys::ResizeObserver,
        scroll_cb: Closure<dyn FnMut()>,
        _resize_cb: Closure<dyn FnMut(js_sys::Array)>,
    }

    let rail_el = move || {
        web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(rail_id))
    };
    let measure = move || {
        let Some(el) = rail_el() else {
            return;
        };
        let left = f64::from(el.scroll_left());
        let max = f64::from(el.scroll_width() - el.client_width());
        let prev = left > 1.0;
        let next = max - left > 1.0;
        if can_prev.try_get_untracked() != Some(prev) {
            let _ = can_prev.try_set(prev);
        }
        if can_next.try_get_untracked() != Some(next) {
            let _ = can_next.try_set(next);
        }
    };

    let guard = StoredValue::new_local(Option::<RailWatch>::None);
    request_animation_frame(move || {
        let Some(el) = rail_el() else {
            return;
        };
        measure();
        let scroll_cb = Closure::<dyn FnMut()>::new(measure);
        let resize_cb = Closure::<dyn FnMut(js_sys::Array)>::new(move |_: js_sys::Array| measure());
        let _ = el.add_event_listener_with_callback("scroll", scroll_cb.as_ref().unchecked_ref());
        if let Ok(observer) = web_sys::ResizeObserver::new(resize_cb.as_ref().unchecked_ref()) {
            observer.observe(&el);
            let _ = guard.try_set_value(Some(RailWatch {
                el,
                observer,
                scroll_cb,
                _resize_cb: resize_cb,
            }));
        }
    });
    on_cleanup(move || {
        if let Some(Some(watch)) = guard.try_update_value(Option::take) {
            watch.observer.disconnect();
            let _ = watch.el.remove_event_listener_with_callback(
                "scroll",
                watch.scroll_cb.as_ref().unchecked_ref(),
            );
        }
    });
}

/// "17m left" for a resume card: the unwatched share of the runtime, or empty
/// when less than a minute remains.
fn time_left_label(runtime_minutes: u32, played_percentage: f32) -> String {
    let left =
        (runtime_minutes as f32 * (1.0 - played_percentage.clamp(0.0, 100.0) / 100.0)).round();
    if left < 1.0 {
        String::new()
    } else {
        format!("{} left", format_runtime(left as u32))
    }
}

fn format_item_meta(item: &MediaItem) -> String {
    if let Some(sub) = item.subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
        return sub.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    if let (Some(s), Some(e)) = (item.season_number, item.episode_number) {
        parts.push(format!("S{s:02}E{e:02}"));
    }
    if let Some(year) = item.year {
        parts.push(year.to_string());
    }
    if let Some(mins) = item.runtime_minutes {
        let rt = format_runtime(mins);
        if !rt.is_empty() {
            parts.push(rt);
        }
    }
    if let Some(rating) = item.community_rating {
        parts.push(format!("{rating:.1}"));
    }
    if parts.is_empty() {
        item.kind.label().to_string()
    } else {
        parts.join(" · ")
    }
}

fn draft_continuity_target(draft: &SyncedDraft) -> Option<(String, String)> {
    let payload = draft.payload_json.trim();
    if payload.is_empty() || payload == "{}" {
        return None;
    }
    // Skip empty JSON drafts where every string field is empty and media_ref is null.
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(payload) {
        if let Some(obj) = val.as_object() {
            let has_content = obj.values().any(|v| match v {
                serde_json::Value::String(s) => !s.trim().is_empty(),
                serde_json::Value::Null => false,
                serde_json::Value::Bool(b) => *b,
                serde_json::Value::Array(a) => !a.is_empty(),
                serde_json::Value::Object(o) => !o.is_empty(),
                serde_json::Value::Number(_) => true,
            });
            if !has_content {
                return None;
            }
        }
    }

    let scope = draft.scope.as_str();
    if scope == "issue:new" {
        return Some((
            "/issues?new=1".to_string(),
            "Unsent problem report draft".to_string(),
        ));
    }
    if let Some(issue_id) = scope.strip_prefix("issue:comment:") {
        if !issue_id.is_empty() {
            return Some((
                format!("/issues?id={issue_id}"),
                "Unsent reply on a problem report".to_string(),
            ));
        }
    }
    if let Some(thread_id) = scope.strip_prefix("chat:thread:") {
        if !thread_id.is_empty() {
            return Some((
                format!("/discuss?thread={thread_id}"),
                "Unsent reply in a chat thread".to_string(),
            ));
        }
    }
    if let Some(channel_slug) = scope.strip_prefix("chat:") {
        if !channel_slug.is_empty() {
            let channel_name = match channel_slug {
                "tv" => "TV shows",
                "movies" => "Movies",
                "live-tv" => "Live TV",
                other => other,
            };
            return Some((
                format!("/discuss?channel={channel_slug}"),
                format!("Unsent message draft in {channel_name}"),
            ));
        }
    }
    None
}

/// Whether a `MediaItem` can open inside McHub's native `/watch/{id}` player.
fn is_playable_item(item: &MediaItem) -> bool {
    mchub_models::is_safe_media_id(&item.id)
        && matches!(
            item.kind,
            MediaKind::Movie | MediaKind::Series | MediaKind::Episode | MediaKind::LiveTv
        )
}

/// Preserve native browser behavior for modified or non-primary clicks on SPA links.
fn is_plain_primary_click(ev: &leptos::ev::MouseEvent) -> bool {
    ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key()
}

/// Clear, labeled card actions so every viewer immediately knows what each button does.
#[component]
fn CardActions(
    item: MediaItem,
    #[prop(optional)] show_watch: bool,
    #[prop(optional)] direct_resume: bool,
) -> impl IntoView {
    let ctx = crate::app();
    let playable = is_playable_item(&item);
    let watch_id = item.id.clone();
    let should_resume = direct_resume
        && item.kind != MediaKind::LiveTv
        && item.played_percentage.is_none_or(|p| p > 0.0);
    let watch_href = if should_resume {
        format!("/watch/{watch_id}?start=resume")
    } else {
        format!("/watch/{watch_id}")
    };
    let jf_url = item.jellyfin_url.clone();
    let item_for_discuss = item.clone();
    let item_for_issue = item.clone();
    let title = item.title.clone();
    let watch_aria = format!("Watch {title}");
    let jf_aria = format!("Open {title} in Jellyfin");
    let chat_aria = format!("Chat about {title}");
    let issue_aria = format!("Report a problem with {title}");
    let fallback_jf_url = (!playable).then(|| jf_url.clone()).flatten();
    let secondary_jf_url = playable.then_some(jf_url).flatten();

    view! {
        <div class="mh-media-actions">
            {show_watch.then(|| if playable {
                let id_click = watch_id.clone();
                let nav_target = watch_href.clone();
                view! {
                    <a
                        class="mh-card-action mh-card-action--label"
                        href=watch_href.clone()
                        aria-label=watch_aria.clone()
                        title="Watch now"
                        on:click=move |ev| {
                            if is_plain_primary_click(&ev) {
                                ev.prevent_default();
                                if mchub_models::is_safe_media_id(&id_click) {
                                    ctx.navigate(&nav_target);
                                }
                            }
                        }
                    >
                        <Icon name=IconName::Play class="af-icon--sm" />
                        <span>"Watch"</span>
                    </a>
                }
                .into_any()
            } else {
                match fallback_jf_url {
                    Some(url) => view! {
                        <a
                            class="mh-card-action mh-card-action--label"
                            href=url
                            target="_blank"
                            rel="noopener noreferrer"
                            aria-label=watch_aria.clone()
                            title="Watch now"
                        >
                            <Icon name=IconName::Play class="af-icon--sm" />
                            <span>"Watch"</span>
                        </a>
                    }
                    .into_any(),
                    None => view! {
                        <button
                            type="button"
                            class="mh-card-action mh-card-action--label"
                            aria-label=watch_aria.clone()
                            title="Watch now"
                            on:click=move |_| {
                                ctx.show_toast(
                                    "accent",
                                    "Demo mode — connect a media server to launch playback.",
                                );
                            }
                        >
                            <Icon name=IconName::Play class="af-icon--sm" />
                            <span>"Watch"</span>
                        </button>
                    }
                    .into_any(),
                }
            })}
            <button
                type="button"
                class="mh-card-action mh-card-action--sub"
                aria-label=chat_aria
                title="Talk about this in Chat"
                on:click=move |_| ctx.open_discuss_with_media(&item_for_discuss)
            >
                <Icon name=IconName::MessageSquare class="af-icon--sm" />
                <span>"Chat"</span>
            </button>
            <button
                type="button"
                class="mh-card-action mh-card-action--sub"
                aria-label=issue_aria
                title="Report a problem with this title"
                on:click=move |_| ctx.open_issue_with_media(&item_for_issue)
            >
                <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                <span>"Help"</span>
            </button>
            {secondary_jf_url.map(|url| view! {
                <a
                    class="mh-card-action mh-card-action--ext"
                    href=url
                    target="_blank"
                    rel="noopener noreferrer"
                    aria-label=jf_aria
                    title="Open in Jellyfin"
                >
                    <Icon name=IconName::ExternalLink class="af-icon--sm" />
                </a>
            })}
        </div>
    }
}

#[component]
fn MediaCard(
    item: MediaItem,
    #[prop(optional)] wide: bool,
    #[prop(optional)] direct_resume: bool,
) -> impl IntoView {
    let ctx = crate::app();
    let pct = item.played_percentage.map(|p| p.clamp(0.0, 100.0));
    // A resume card shows progress once, as the bar under the art; the meta line
    // turns it into the time left.
    let meta = match (wide, pct, item.runtime_minutes) {
        (true, Some(p), Some(mins)) => {
            let left = time_left_label(mins, p);
            let base = format_item_meta(&item);
            if left.is_empty() {
                base
            } else {
                format!("{base} · {left}")
            }
        }
        _ => format_item_meta(&item),
    };
    let meta_title = meta.clone();
    let rating = item.community_rating.filter(|r| *r > 0.0);
    let title = item.title.clone();
    let title_attr = title.clone();
    let watch_aria = format!("Watch {title}");
    let playable = is_playable_item(&item);
    let watch_id = item.id.clone();
    let should_resume = direct_resume
        && item.kind != MediaKind::LiveTv
        && item.played_percentage.is_none_or(|p| p > 0.0);
    let watch_href = if should_resume {
        format!("/watch/{watch_id}?start=resume")
    } else {
        format!("/watch/{watch_id}")
    };
    let opens_detail = playable && !wide && item.kind != MediaKind::LiveTv;
    let launch_href = if opens_detail {
        crate::pages::library::title_href(&watch_id)
    } else {
        watch_href
    };
    let launch_aria = if opens_detail {
        format!("View details for {title}")
    } else {
        watch_aria.clone()
    };
    let jf_url = item.jellyfin_url.clone();

    let play_cls = if wide {
        "mh-poster-play mh-poster-play--always"
    } else {
        "mh-poster-play"
    };

    let overlay = view! {
        <>
            {(!opens_detail).then(|| view! {
                <span class=play_cls aria-hidden="true">
                    <Icon name=IconName::Play class="af-icon--sm" />
                </span>
            })}
            {match (wide, pct, rating) {
                (true, Some(p), _) => view! {
                    <>
                        <span
                            class="mh-poster-progress"
                            role="progressbar"
                            aria-label="Watched"
                            aria-valuemin="0"
                            aria-valuemax="100"
                            aria-valuenow=format!("{p:.0}")
                        >
                            <span class="mh-poster-progress-fill" style:width=format!("{p:.1}%")></span>
                        </span>
                    </>
                }
                .into_any(),
                (false, _, Some(r)) => view! {
                    <span class="mh-poster-tag">
                        <Icon name=IconName::Star class="af-icon--sm" />
                        {format!("{r:.1}")}
                    </span>
                }
                .into_any(),
                _ => ().into_any(),
            }}
        </>
    };

    let card_cls = if wide {
        "mh-media-card mh-media-card--wide"
    } else {
        "mh-media-card"
    };

    let launch_inner = view! {
        <PosterThumb item=item.clone() wide=wide>{overlay}</PosterThumb>
        <div class="mh-media-body">
            <h3 class="mh-media-title" title=title_attr>{title}</h3>
            <p class="mh-media-meta" title=meta_title>{meta}</p>
        </div>
    };

    view! {
        <article class=card_cls>
            {if playable {
                let nav_target = launch_href.clone();
                view! {
                    <a
                        class="mh-media-launch"
                        href=launch_href
                        aria-label=launch_aria
                        on:click=move |ev| {
                            if is_plain_primary_click(&ev) {
                                ev.prevent_default();
                                if mchub_models::is_safe_media_id(&watch_id) {
                                    if opens_detail {
                                        crate::pages::library::remember_title_origin(
                                            &ctx.path.get_untracked(),
                                        );
                                    }
                                    ctx.navigate(&nav_target);
                                }
                            }
                        }
                    >
                        {launch_inner}
                    </a>
                }
                .into_any()
            } else {
                match jf_url {
                    Some(url) => view! {
                        <a
                            class="mh-media-launch"
                            href=url
                            target="_blank"
                            rel="noopener noreferrer"
                            aria-label=watch_aria
                        >
                            {launch_inner}
                        </a>
                    }
                    .into_any(),
                    None => view! {
                        <button
                            type="button"
                            class="mh-media-launch"
                            aria-label=watch_aria
                            on:click=move |_| {
                                ctx.show_toast(
                                    "accent",
                                    "Demo mode — connect a media server to launch playback.",
                                );
                            }
                        >
                            {launch_inner}
                        </button>
                    }
                    .into_any(),
                }
            }}
            // Only a resume card carries the Watch / Chat / Help row. A poster card
            // is the Library's card: the whole card opens the title (or plays a
            // channel), so a shelf of them is not a stack of identical rows.
            {wide.then(|| view! {
                <CardActions item=item show_watch=true direct_resume=direct_resume />
            })}
        </article>
    }
}

#[component]
fn LiveChannelCard(item: MediaItem) -> impl IntoView {
    let ch_num = item.channel_number.clone();
    let prog = item
        .current_program
        .clone()
        .or_else(|| item.subtitle.clone())
        .unwrap_or_else(|| "Live broadcast".to_string());
    let progress = item.current_program_progress.map(|p| p.clamp(0.0, 100.0));
    let remaining = item
        .current_program_end
        .as_deref()
        .and_then(fmt_remaining_time);
    let next_prog = item.next_program.clone();
    let next_start = item
        .next_program_start
        .as_deref()
        .map(fmt_short_time)
        .filter(|s| s != "—");
    let name = item.title.clone();
    let name_attr = name.clone();

    view! {
        <article class="mh-live-card">
            <div class="mh-live-body">
                <div class="mh-live-head">
                    <span class="mh-live-flag">
                        <Dot tone="ok" />
                        "On air"
                    </span>
                    {ch_num.map(|num| view! {
                        <span class="mh-live-ch-num" title="Channel number">{format!("CH {num}")}</span>
                    })}
                </div>
                <h3 class="mh-live-name" title=name_attr>{name}</h3>
                <p class="mh-live-prog">{prog}</p>
                {(progress.is_some() || remaining.is_some()).then(|| {
                    let pct = progress.unwrap_or(0.0);
                    view! {
                        <div class="mh-live-progress-row">
                            <div
                                class="af-v2-meter"
                                role="progressbar"
                                aria-label="Broadcast progress"
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow=format!("{pct:.0}")
                            >
                                <div class="af-v2-meter-fill" style:width=format!("{pct:.1}%")></div>
                            </div>
                            {remaining.map(|rem| view! { <span class="mh-live-rem">{rem}</span> })}
                        </div>
                    }
                })}
                {next_prog.map(|next_title| {
                    let label = match next_start {
                        Some(ref t) => format!("Up next · {t} · {next_title}"),
                        None => format!("Up next · {next_title}"),
                    };
                    let title_attr = label.clone();
                    view! {
                        <p class="mh-live-next" title=title_attr>{label}</p>
                    }
                })}
            </div>
            <CardActions item=item show_watch=true />
        </article>
    }
}

#[component]
fn UpcomingDropCard(drop_item: UpcomingDrop) -> impl IntoView {
    let ctx = crate::app();
    let icon = match drop_item.kind {
        MediaKind::Movie => IconName::Film,
        _ => IconName::Tv,
    };
    let when_label = fmt_upcoming_date(&drop_item.release_date);
    let is_soon = when_label == "Today" || when_label == "Tomorrow";
    let when_cls = if is_soon {
        "mh-upcoming-when mh-upcoming-when--soon"
    } else {
        "mh-upcoming-when"
    };
    let title = drop_item.title.clone();
    let title_attr = title.clone();
    let status_chip = if drop_item.available {
        ("ok", "Ready to watch")
    } else if drop_item.monitored {
        ("accent", "Auto-adding")
    } else {
        ("idle", "Scheduled")
    };
    let detail = drop_item.detail;

    match drop_item.tmdb_id {
        Some(tmdb_id) => {
            let kind_slug = match drop_item.kind {
                MediaKind::Movie => "movie",
                _ => "tv",
            };
            let target = format!("/requests/{kind_slug}/{tmdb_id}");
            let aria_label = format!("View {title} in Requests");
            view! {
                <button
                    type="button"
                    class="af-v2-card mh-upcoming-card mh-upcoming-card--link"
                    aria-label=aria_label
                    on:click=move |_| ctx.navigate(&target)
                >
                    <span class="mh-upcoming-head">
                        <span class=when_cls>
                            <Icon name=icon class="af-icon--sm" />
                            <span>{when_label}</span>
                        </span>
                        <Chip tone=status_chip.0 xs=true>{status_chip.1}</Chip>
                    </span>
                    <span class="mh-upcoming-title" title=title_attr>{title}</span>
                    {detail.map(|d| view! { <span class="mh-upcoming-detail">{d}</span> })}
                </button>
            }
            .into_any()
        }
        None => view! {
            <article class="af-v2-card mh-upcoming-card">
                <div class="mh-upcoming-head">
                    <span class=when_cls>
                        <Icon name=icon class="af-icon--sm" />
                        <span>{when_label}</span>
                    </span>
                    <Chip tone=status_chip.0 xs=true>{status_chip.1}</Chip>
                </div>
                <h3 class="mh-upcoming-title" title=title_attr>{title}</h3>
                {detail.map(|d| view! { <p class="mh-upcoming-detail">{d}</p> })}
            </article>
        }
        .into_any(),
    }
}

/// Composite bordered media-card skeleton shelf used while the library loads.
#[component]
fn ShelfSkeleton(#[prop(optional)] wide: bool, count: usize) -> impl IntoView {
    let grid = if wide {
        "mh-media-grid mh-media-grid--wide"
    } else {
        "mh-media-grid"
    };
    let poster_cls = if wide {
        "af-v2-skeleton mh-skeleton-poster mh-skeleton-poster--wide"
    } else {
        "af-v2-skeleton mh-skeleton-poster"
    };
    view! {
        <div class=grid aria-hidden="true">
            {(0..count)
                .map(|_| {
                    view! {
                        <div class="mh-media-card mh-skeleton-shell">
                            <div class=poster_cls></div>
                            <div class="mh-skeleton-body">
                                <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--title"></span>
                                <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--meta"></span>
                            </div>
                            <div class="mh-skeleton-foot">
                                <span class="af-v2-skeleton mh-skeleton-pill"></span>
                                <span class="af-v2-skeleton mh-skeleton-pill"></span>
                            </div>
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}

/// Live TV card skeleton strip used during initial Home load.
#[component]
fn LiveSkeleton(count: usize) -> impl IntoView {
    view! {
        <div class="mh-live-grid" aria-hidden="true">
            {(0..count)
                .map(|_| {
                    view! {
                        <div class="mh-live-card mh-skeleton-shell">
                            <div class="mh-skeleton-body">
                                <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--meta"></span>
                                <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--title"></span>
                                <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--meta"></span>
                            </div>
                            <div class="mh-skeleton-foot">
                                <span class="af-v2-skeleton mh-skeleton-pill"></span>
                                <span class="af-v2-skeleton mh-skeleton-pill"></span>
                            </div>
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}

/// Section heading with an inline quiet tabular count, optional rail arrows, and optional link action.
#[component]
fn ShelfHead(
    #[prop(into)] title: String,
    #[prop(optional)] count: Option<usize>,
    #[prop(optional, into)] meta: String,
    #[prop(optional)] rail_id: Option<&'static str>,
    #[prop(optional, into)] link_label: String,
    #[prop(optional, into)] link_aria: String,
    #[prop(optional)] link_href: Option<&'static str>,
    #[prop(optional)] on_link: Option<Callback<()>>,
    #[prop(optional, into)] secondary_link_label: String,
    #[prop(optional)] on_secondary_link: Option<Callback<()>>,
) -> impl IntoView {
    let ctx = crate::app();
    let title_for_prev = title.clone();
    let title_for_next = title.clone();
    let link_aria_opt = (!link_aria.is_empty()).then_some(link_aria);
    view! {
        <div class="af-v2-section-head">
            <h2 class="af-v2-section-title">
                {title}
                {count.map(|c| view! { <span class="af-v2-section-count">{c}</span> })}
                {(!meta.is_empty()).then(|| view! { <span class="af-v2-section-meta">{meta}</span> })}
            </h2>
            <div class="af-v2-section-actions">
                {rail_id.map(|rid| {
                    let prev_aria = format!("Scroll {title_for_prev} left");
                    let next_aria = format!("Scroll {title_for_next} right");
                    // Arrows only exist while the rail overflows; the direction
                    // with nothing left to reveal is disabled.
                    let can_prev = RwSignal::new(false);
                    let can_next = RwSignal::new(false);
                    watch_rail_overflow(rid, can_prev, can_next);
                    view! {
                        <Show when=move || can_prev.get() || can_next.get()>
                            <div class="mh-rail-nav">
                                <button
                                    type="button"
                                    class="af-v2-icon-btn af-v2-icon-btn--sm mh-rail-btn"
                                    data-variant="ghost"
                                    aria-label=prev_aria.clone()
                                    disabled=move || !can_prev.get()
                                    on:click=move |_| scroll_rail_by(rid, -1.0)
                                >
                                    <Icon name=IconName::ChevronLeft class="af-icon--sm" />
                                </button>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn af-v2-icon-btn--sm mh-rail-btn"
                                    data-variant="ghost"
                                    aria-label=next_aria.clone()
                                    disabled=move || !can_next.get()
                                    on:click=move |_| scroll_rail_by(rid, 1.0)
                                >
                                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                </button>
                            </div>
                        </Show>
                    }
                })}
                {on_secondary_link.map(|cb| {
                    view! {
                        <button
                            type="button"
                            class="af-v2-section-link"
                            on:click=move |_| cb.run(())
                        >
                            <span>{secondary_link_label.clone()}</span>
                            <Icon name=IconName::ChevronRight class="af-icon--sm" />
                        </button>
                    }
                })}
                {if let Some(href) = link_href {
                    view! {
                        <a
                            class="af-v2-section-link"
                            href=href
                            aria-label=link_aria_opt.clone()
                            on:click=move |ev| {
                                if is_plain_primary_click(&ev) {
                                    ev.prevent_default();
                                    ctx.navigate(href);
                                }
                            }
                        >
                            <span>{link_label.clone()}</span>
                            <Icon name=IconName::ChevronRight class="af-icon--sm" />
                        </a>
                    }
                    .into_any()
                } else if let Some(cb) = on_link {
                    view! {
                        <button
                            type="button"
                            class="af-v2-section-link"
                            aria-label=link_aria_opt.clone()
                            on:click=move |_| cb.run(())
                        >
                            <span>{link_label.clone()}</span>
                            <Icon name=IconName::ChevronRight class="af-icon--sm" />
                        </button>
                    }
                    .into_any()
                } else {
                    ().into_any()
                }}
            </div>
        </div>
    }
}

#[component]
pub fn HomePage() -> impl IntoView {
    let ctx = crate::app();

    // Shared search state while this device mirrors the others; its own otherwise.
    let initial_ws = ctx.hydration_workspace_state();
    let home_data = RwSignal::new(None::<MediaHomeResponse>);
    let loading = RwSignal::new(true);
    let load_error = RwSignal::new(None::<String>);
    let home_seq = RwSignal::new(0u64);
    let last_refreshed = RwSignal::new(None::<String>);

    // Fine-grained KPI count signals so WS chat/issue updates never rebuild the 5 media shelves (P-03).
    let total_messages_count = RwSignal::new(0u64);
    let open_issues_count = RwSignal::new(0u64);
    let investigating_issues_count = RwSignal::new(0u64);
    let resolved_issues_count = RwSignal::new(0u64);

    let onboarding_key = ctx
        .session
        .with_untracked(|s| {
            s.as_ref()
                .map(|sess| format!("mchub_onboarding_dismissed_{}", sess.user.id))
        })
        .unwrap_or_else(|| "mchub_onboarding_dismissed".to_string());
    let onboarding_dismissed = RwSignal::new(read_storage(&onboarding_key).as_deref() == Some("1"));
    let onboarding_key_store = StoredValue::new(onboarding_key);

    let search_query = RwSignal::new(initial_ws.home_search_query.clone());
    let search_kind = RwSignal::new(initial_ws.home_search_kind.clone());
    let search_results = RwSignal::new(Vec::<MediaItem>::new());
    let search_loading = RwSignal::new(false);
    let search_error = RwSignal::new(None::<String>);
    let search_seq = RwSignal::new(0u64);
    let sync_search_seq = RwSignal::new(0u64);
    let dismissed_draft_key = RwSignal::new(None::<(String, i64)>);

    let push_search_workspace = move |q: String, kind: String| {
        let mut patch = ctx.new_workspace_patch();
        patch.home_search_query = Some(q.clone());
        patch.home_search_kind = Some(kind);
        patch.last_path = Some("/".to_string());
        let trimmed = q.trim();
        patch.last_activity_summary = Some(if trimmed.is_empty() {
            "Home".to_string()
        } else {
            format!("Searching “{trimmed}”")
        });
        ctx.push_workspace_patch(patch);
    };

    let schedule_search_workspace_push = move |q: String, kind: String| {
        let seq = sync_search_seq.get_untracked().wrapping_add(1);
        sync_search_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if sync_search_seq.try_get_untracked() != Some(seq) {
                return;
            }
            push_search_workspace(q, kind);
        });
    };

    let fetch_home = move || {
        let Some(prev_seq) = home_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        home_seq.set(seq);
        loading.set(true);
        load_error.set(None);
        spawn_local(async move {
            let res = if seq == 1 {
                match crate::startup::take_boot_json::<MediaHomeResponse>("/api/hub/media/home")
                    .await
                {
                    crate::startup::BootPrefetch::Ready(Ok(data)) => Ok(data),
                    _ => api_get::<MediaHomeResponse>("/api/hub/media/home").await,
                }
            } else {
                api_get::<MediaHomeResponse>("/api/hub/media/home").await
            };
            if home_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match res {
                Ok(data) => {
                    let active_issues =
                        (data.counts.open_issues + data.counts.investigating_issues) as i64;
                    let _ = ctx.open_issues_count.try_set(active_issues);
                    let _ = total_messages_count.try_set(data.counts.total_messages);
                    let _ = open_issues_count.try_set(data.counts.open_issues);
                    let _ = investigating_issues_count.try_set(data.counts.investigating_issues);
                    let _ = resolved_issues_count.try_set(data.counts.resolved_issues);
                    let _ = home_data.try_set(Some(data));
                    let _ = loading.try_set(false);
                    if seq > 1 {
                        let now = js_sys::Date::new_0();
                        let stamp = format!("{:02}:{:02}", now.get_hours(), now.get_minutes());
                        let _ = last_refreshed.try_set(Some(format!("Updated {stamp}")));
                    }
                }
                Err(err) => {
                    let _ = load_error.try_set(Some(err.message));
                    let _ = loading.try_set(false);
                }
            }
        });
    };

    let trigger_search = move |q_raw: String, kind_raw: String| {
        let Some(prev_seq) = search_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        search_seq.set(seq);

        let trimmed = q_raw.trim().to_string();
        if trimmed.is_empty() {
            let _ = search_results.try_set(Vec::new());
            let _ = search_loading.try_set(false);
            let _ = search_error.try_set(None);
            return;
        }

        let _ = search_loading.try_set(true);
        let _ = search_error.try_set(None);

        spawn_local(async move {
            TimeoutFuture::new(250).await;
            if search_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let mut url = format!(
                "/api/hub/media/search?q={}&limit=12",
                encode_uri_component(&trimmed)
            );
            if !kind_raw.is_empty() {
                url.push_str("&kind=");
                url.push_str(&encode_uri_component(&kind_raw));
            }
            let res = api_get::<MediaSearchResponse>(&url).await;
            if search_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match res {
                Ok(resp) => {
                    let _ = search_error.try_set(resp.jellyfin_error);
                    let _ = search_results.try_set(resp.items);
                }
                Err(err) => {
                    let _ = search_error.try_set(Some(err.message));
                    let _ = search_results.try_set(Vec::new());
                }
            }
            let _ = search_loading.try_set(false);
        });
    };

    fetch_home();
    if !initial_ws.home_search_query.trim().is_empty() {
        trigger_search(initial_ws.home_search_query, initial_ws.home_search_kind);
    }

    // Re-fetch Home shelves & overview counts after WebSocket reconnect or lag resync.
    let initial_resync_epoch = ctx.resync_epoch.get_untracked();
    let last_resync_epoch = RwSignal::new(initial_resync_epoch);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync_epoch.get_untracked() {
            return;
        }
        last_resync_epoch.set(epoch);
        fetch_home();
    });

    // Live WebSocket synchronization for search continuity and real-time overview counts.
    let initial_ws_seq = ctx
        .ws_event
        .get_untracked()
        .map(|(seq, _)| seq)
        .unwrap_or(0);
    let last_ws_seq = RwSignal::new(initial_ws_seq);
    Effect::new(move |_| {
        let Some((seq, ev)) = ctx.ws_event.get() else {
            return;
        };
        if seq <= last_ws_seq.get_untracked() {
            return;
        }
        last_ws_seq.set(seq);

        match ev {
            WsServerEvent::WorkspaceStateSynced {
                state,
                origin_device_id,
                ..
            } if origin_device_id != ctx.local_device_id()
                && ctx.follow_live_devices.get_untracked() =>
            {
                let cur_q = search_query.get_untracked();
                let cur_k = search_kind.get_untracked();
                if state.home_search_query != cur_q || state.home_search_kind != cur_k {
                    search_query.set(state.home_search_query.clone());
                    search_kind.set(state.home_search_kind.clone());
                    trigger_search(state.home_search_query, state.home_search_kind);
                }
            }
            WsServerEvent::SyncSnapshot { snapshot }
                if ctx.follow_live_devices.get_untracked()
                    && search_query.get_untracked().trim().is_empty()
                    && !snapshot.state.home_search_query.trim().is_empty() =>
            {
                search_query.set(snapshot.state.home_search_query.clone());
                search_kind.set(snapshot.state.home_search_kind.clone());
                trigger_search(
                    snapshot.state.home_search_query,
                    snapshot.state.home_search_kind,
                );
            }
            WsServerEvent::MessageCreated { message } if message.parent_id.is_none() => {
                let _ = total_messages_count.try_update(|c| *c = c.saturating_add(1));
            }
            WsServerEvent::MessageDeleted {
                parent_id: None, ..
            } => {
                let _ = total_messages_count.try_update(|c| *c = c.saturating_sub(1));
            }
            WsServerEvent::MessagesPurged {
                messages: purged, ..
            } => {
                let root_count = purged.iter().filter(|m| m.parent_id.is_none()).count() as u64;
                let _ = total_messages_count.try_update(|c| *c = c.saturating_sub(root_count));
            }
            WsServerEvent::IssueCreated { counts, .. }
            | WsServerEvent::IssueUpdated { counts, .. }
            | WsServerEvent::IssueDeleted { counts, .. }
            | WsServerEvent::IssueMerged { counts, .. } => {
                let active = (counts.open + counts.investigating).max(0);
                let _ = ctx.open_issues_count.try_set(active);
                let _ = open_issues_count.try_set(counts.open.max(0) as u64);
                let _ = investigating_issues_count.try_set(counts.investigating.max(0) as u64);
                let _ = resolved_issues_count.try_set(counts.resolved.max(0) as u64);
            }
            _ => {}
        }
    });

    let display_name = move || {
        ctx.session
            .get()
            .map(|s| {
                let raw = if s.user.display_name.trim().is_empty() {
                    s.user.username.as_str()
                } else {
                    s.user.display_name.as_str()
                };
                clean_display_name(raw)
            })
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "there".to_string())
    };

    let continuity_banner = Memo::new(move |_| {
        if let Some((target_path, summary, dev_label)) = ctx.continuity_resume.get() {
            let label = if dev_label.trim().is_empty() {
                "another device".to_string()
            } else {
                dev_label
            };
            return Some((target_path, summary, label, None::<(String, i64)>));
        }

        let local_id = ctx.local_device_id();
        let dismissed = dismissed_draft_key.get();
        ctx.synced_drafts.with(|map| {
            let mut candidates: Vec<&SyncedDraft> = map
                .values()
                .filter(|d| d.updated_by_device_id != local_id)
                .filter(|d| dismissed.as_ref() != Some(&(d.scope.clone(), d.revision)))
                .collect();
            candidates.sort_by(|a, b| {
                b.updated_at
                    .cmp(&a.updated_at)
                    .then_with(|| b.revision.cmp(&a.revision))
            });
            for draft in candidates {
                if let Some((target_path, summary)) = draft_continuity_target(draft) {
                    let dev_label = if draft.updated_by_device_label.trim().is_empty() {
                        "another device".to_string()
                    } else {
                        draft.updated_by_device_label.clone()
                    };
                    return Some((
                        target_path,
                        summary,
                        dev_label,
                        Some((draft.scope.clone(), draft.revision)),
                    ));
                }
            }
            None
        })
    });

    let jf_val = Signal::derive(move || match home_data.get() {
        None => {
            if loading.get() {
                "Checking…".to_string()
            } else {
                "Offline".to_string()
            }
        }
        Some(d) => {
            if d.jellyfin_online {
                "Online".to_string()
            } else {
                "Offline".to_string()
            }
        }
    });

    let jf_meta = Signal::derive(move || match home_data.get() {
        None => "Connecting to your media library".to_string(),
        Some(d) => format!(
            "{} movies · {} TV shows",
            d.library.movies_count, d.library.series_count
        ),
    });

    let jf_tone = Signal::derive(move || match home_data.get() {
        None => "idle".to_string(),
        Some(d) => {
            if d.jellyfin_online {
                "ok".to_string()
            } else {
                "bad".to_string()
            }
        }
    });

    let seerr_val = Signal::derive(move || match ctx.session.get() {
        None => "Checking…".to_string(),
        Some(s) => {
            if s.seerr.connected {
                "Ready".to_string()
            } else if s.seerr.configured || s.seerr.demo_mode {
                "Sign in needed".to_string()
            } else {
                "Not set up".to_string()
            }
        }
    });

    let seerr_meta = Signal::derive(|| "Ask for movies or TV shows".to_string());

    let seerr_tone = Signal::derive(move || match ctx.session.get() {
        None => "idle".to_string(),
        Some(s) => {
            if s.seerr.connected {
                "ok".to_string()
            } else if s.seerr.configured || s.seerr.demo_mode {
                "warn".to_string()
            } else {
                "idle".to_string()
            }
        }
    });

    let chat_val = Signal::derive(move || total_messages_count.get().to_string());

    // Prefer live WebSocket presence; fall back to the snapshot while disconnected.
    let chat_meta = Signal::derive(move || {
        let online = if ctx.ws_connected.get() {
            ctx.online_users.with(|u| u.len() as u64)
        } else {
            home_data
                .with(|d| d.as_ref().map(|d| d.counts.online_users))
                .unwrap_or_else(|| ctx.online_users.with(|u| u.len() as u64))
        };
        if online <= 1 {
            "Join the show talk".to_string()
        } else {
            format!("{online} people online")
        }
    });

    let chat_tone = Signal::derive(|| "accent".to_string());

    let issues_val = Signal::derive(move || {
        let _ = resolved_issues_count.get();
        let active = open_issues_count.get() + investigating_issues_count.get();
        if home_data.with(Option::is_some) {
            active.to_string()
        } else {
            ctx.open_issues_count.get().max(0).to_string()
        }
    });

    let issues_meta = Signal::derive(|| "Report buffering or subtitle issues".to_string());

    let issues_tone = Signal::derive(move || {
        let active = if home_data.with(Option::is_some) {
            open_issues_count.get() + investigating_issues_count.get()
        } else {
            ctx.open_issues_count.get().max(0) as u64
        };
        if active > 0 {
            "warn".to_string()
        } else {
            "ok".to_string()
        }
    });

    let kind_filters: [(&'static str, &'static str); 4] = [
        ("", "All"),
        (MediaKind::Series.as_str(), "TV shows"),
        (MediaKind::Movie.as_str(), "Movies"),
        (MediaKind::LiveTv.as_str(), "Live TV"),
    ];

    let go_seerr = Callback::new(move |_| ctx.navigate("/requests"));
    let go_discuss = Callback::new(move |_| ctx.navigate("/discuss"));
    let go_issues = Callback::new(move |_| ctx.navigate("/issues"));
    let go_live = Callback::new(move |_| ctx.navigate("/discuss?channel=live-tv"));
    let go_epg = Callback::new(move |_| ctx.navigate("/epg"));

    let clear_search = move || {
        let kind = search_kind.get_untracked();
        search_query.set(String::new());
        trigger_search(String::new(), kind.clone());
        push_search_workspace(String::new(), kind);
    };

    let reset_filter = move || {
        search_kind.set(String::new());
        let q = search_query.get_untracked();
        push_search_workspace(q, String::new());
    };

    view! {
        <section class="af-page mh-home" data-ui="v2">
            <header class="af-v2-page-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">
                        {move || format!("{}, {}", time_of_day_greeting(), first_name_token(&display_name()))}
                    </h1>
                    <p class="af-v2-lede">
                        "Pick up your shows, search the library, or ask for something new."
                    </p>
                    {move || {
                        home_data.with(|opt| {
                            opt.as_ref().map(|d| {
                                let tone = if d.jellyfin_online { "ok" } else { "warn" };
                                let state = if d.jellyfin_online {
                                    "Library online"
                                } else {
                                    "Library offline"
                                };
                                let summary = format!(
                                    "{state} · {} movies · {} TV shows",
                                    d.library.movies_count, d.library.series_count
                                );
                                view! {
                                    <div class="mh-hero-status">
                                        <Dot tone=tone />
                                        // The refresh stamp runs inline so its
                                        // separator spacing matches the summary's.
                                        <span>
                                            {summary}
                                            {move || {
                                                last_refreshed.get().map(|stamp| {
                                                    view! {
                                                        <span class="mh-hero-updated" aria-live="polite">
                                                            {format!(" · {stamp}")}
                                                        </span>
                                                    }
                                                })
                                            }}
                                        </span>
                                    </div>
                                }
                            })
                        })
                    }}
                </div>
                <div class="af-v2-page-actions mh-home-actions">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-page-refresh mh-home-refresh-btn"
                        data-variant="ghost"
                        title="Refresh"
                        disabled=move || loading.get()
                        on:click=move |_| fetch_home()
                    >
                        <span class=move || {
                            if loading.get() {
                                "mh-icon-spin"
                            } else {
                                ""
                            }
                        }>
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        </span>
                        <span class="af-v2-page-refresh-label">"Refresh"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn"
                        on:click=move |_| ctx.navigate("/issues?new=1")
                    >
                        <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                        <span>"Report a problem"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn-primary"
                        on:click=move |_| ctx.navigate("/requests")
                    >
                        <Icon name=IconName::Compass class="af-icon--sm" />
                        <span>"Request a title"</span>
                    </button>
                </div>
            </header>

            {move || {
                continuity_banner.get().map(|(target_path, summary, dev_label, draft_key)| {
                    let target_resume = target_path.clone();
                    let dk_resume = draft_key.clone();
                    let dk_dismiss = draft_key;
                    view! {
                        <div class="mh-continuity-bar" role="region" aria-label="Pick up where you left off">
                            <div class="mh-continuity-copy">
                                <span class="mh-continuity-title">
                                    {format!("Continue from {dev_label}")}
                                </span>
                                <span class="mh-continuity-sub">{summary}</span>
                            </div>
                            <div class="mh-continuity-actions">
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-tone="accent"
                                    on:click=move |_| {
                                        ctx.continuity_resume.set(None);
                                        if let Some(dk) = dk_resume.clone() {
                                            dismissed_draft_key.set(Some(dk));
                                        }
                                        ctx.navigate(&target_resume);
                                    }
                                >
                                    <span>"Resume"</span>
                                </button>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-variant="ghost"
                                    on:click=move |_| {
                                        ctx.dismiss_continuity_resume();
                                        if let Some(dk) = dk_dismiss.clone() {
                                            dismissed_draft_key.set(Some(dk));
                                        }
                                    }
                                >
                                    <span>"Dismiss"</span>
                                </button>
                            </div>
                        </div>
                    }
                })
            }}

            <nav class="mh-home-library-bar" aria-label="Browse library">
                <span class="mh-home-library-label">"Browse"</span>
                {[
                    (mchub_models::LibraryKind::Movies, IconName::Film),
                    (mchub_models::LibraryKind::Shows, IconName::Tv),
                    (mchub_models::LibraryKind::Collections, IconName::LayoutGrid),
                    (mchub_models::LibraryKind::Favorites, IconName::Heart),
                ]
                .into_iter()
                .map(|(lib_kind, icon)| {
                    let href = lib_kind.path();
                    let label = lib_kind.label();
                    view! {
                        <a
                            class="mh-home-lib-chip"
                            href=href
                            on:click=move |ev| {
                                if is_plain_primary_click(&ev) {
                                    ev.prevent_default();
                                    ctx.navigate(href);
                                }
                            }
                        >
                            <Icon name=icon class="af-icon--sm" />
                            <span>{label}</span>
                        </a>
                    }
                })
                .collect_view()}
            </nav>

            {move || {
                if onboarding_dismissed.get() {
                    return None;
                }
                let data = home_data.get()?;
                if !data.continue_watching.is_empty() || !data.up_next.is_empty() {
                    return None;
                }
                let is_admin = ctx.session.with(|s| s.as_ref().is_some_and(|x| x.user.is_admin));
                let seerr_ready = ctx.session.with(|s| s.as_ref().is_some_and(|x| x.seerr.connected));
                let has_announcement = ctx.announcements.with(|list| list.iter().any(|a| a.active));
                let dismiss_onboarding = move |_| {
                    onboarding_dismissed.set(true);
                    onboarding_key_store.with_value(|k| save_storage(k, "1"));
                };

                Some(view! {
                    <section class="af-v2-panel af-v2-panel--pad mh-onboarding" aria-label="Getting started">
                        <div class="mh-onboarding-head">
                            <div class="mh-onboarding-copy">
                                <h2 class="af-v2-section-title">
                                    {if is_admin { "Hub readiness checklist" } else { "Welcome to McHub" }}
                                </h2>
                                <p class="af-v2-hint">
                                    {if is_admin {
                                        "Confirm your connected services so family members can jump right in."
                                    } else {
                                        "Three quick ways to get set up on your favorite screens."
                                    }}
                                </p>
                            </div>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--xs"
                                data-variant="ghost"
                                on:click=dismiss_onboarding
                            >
                                "Dismiss"
                            </button>
                        </div>
                        {if is_admin {
                            view! {
                                <div class="mh-onboarding-grid">
                                    <div class="mh-onboarding-step">
                                        <Dot tone=if data.jellyfin_online { "ok" } else { "warn" } />
                                        <span class="mh-onboarding-step-copy">
                                            <strong>"Media library"</strong>
                                            <span>{if data.jellyfin_online { "Connected and streaming" } else { "Check server connection" }}</span>
                                        </span>
                                    </div>
                                    <button
                                        type="button"
                                        class="mh-onboarding-step mh-onboarding-step--btn"
                                        on:click=move |_| ctx.navigate("/requests")
                                    >
                                        <Dot tone=if seerr_ready { "ok" } else { "warn" } />
                                        <span class="mh-onboarding-step-copy">
                                            <strong>"Requests"</strong>
                                            <span>{if seerr_ready { "Linked and ready" } else { "Connect Requests tab" }}</span>
                                        </span>
                                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-onboarding-step mh-onboarding-step--btn"
                                        on:click=move |_| ctx.announcement_modal_open.set(true)
                                    >
                                        <Dot tone=if has_announcement { "ok" } else { "accent" } />
                                        <span class="mh-onboarding-step-copy">
                                            <strong>"Welcome banner"</strong>
                                            <span>{if has_announcement { "Active announcement published" } else { "Publish a welcome note" }}</span>
                                        </span>
                                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                    </button>
                                </div>
                            }
                            .into_any()
                        } else {
                            view! {
                                <div class="mh-onboarding-grid">
                                    <button
                                        type="button"
                                        class="mh-onboarding-step mh-onboarding-step--btn"
                                        on:click=move |_| ctx.quick_connect_open.set(true)
                                    >
                                        <Icon name=IconName::Tv class="af-icon--sm" />
                                        <span class="mh-onboarding-step-copy">
                                            <strong>"1. Connect TV"</strong>
                                            <span>"Sign in on your living room TV with a code"</span>
                                        </span>
                                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-onboarding-step mh-onboarding-step--btn"
                                        on:click=move |_| ctx.navigate("/requests")
                                    >
                                        <Icon name=IconName::Compass class="af-icon--sm" />
                                        <span class="mh-onboarding-step-copy">
                                            <strong>"2. Request a title"</strong>
                                            <span>"Ask for movies or shows not in the library yet"</span>
                                        </span>
                                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                    </button>
                                    <button
                                        type="button"
                                        class="mh-onboarding-step mh-onboarding-step--btn"
                                        on:click=move |_| ctx.navigate("/discuss")
                                    >
                                        <Icon name=IconName::MessageSquare class="af-icon--sm" />
                                        <span class="mh-onboarding-step-copy">
                                            <strong>"3. Say hi or get help"</strong>
                                            <span>"Join show talk or report playback issues"</span>
                                        </span>
                                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                    </button>
                                </div>
                            }
                            .into_any()
                        }}
                    </section>
                })
            }}

            {move || {
                let err_msg = load_error
                    .get()
                    .or_else(|| home_data.get().and_then(|d| d.jellyfin_error));
                err_msg.map(|msg| {
                    view! {
                        <Callout
                            tone="warn"
                            title="Media library connection issue"
                            body=msg
                        >
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                data-variant="ghost"
                                on:click=move |_| fetch_home()
                            >
                                "Retry"
                            </button>
                        </Callout>
                    }
                })
            }}

            <div class="mh-search-bar" role="search">
                <div class="mh-search-row">
                    <div class="af-v2-search mh-search-field">
                        <Icon name=IconName::Search class="af-icon af-v2-search-icon" />
                        <input
                            id="home-library-search"
                            type="search"
                            class="af-v2-input"
                            placeholder="Search library or Live TV"
                            aria-label="Search the media library"
                            autocomplete="off"
                            prop:value=move || search_query.get()
                            on:input=move |ev| {
                                let val = event_target_value(&ev);
                                let kind = search_kind.get_untracked();
                                search_query.set(val.clone());
                                trigger_search(val.clone(), kind.clone());
                                schedule_search_workspace_push(val, kind);
                            }
                            on:keydown=move |ev: web_sys::KeyboardEvent| {
                                if ev.key() == "Escape" && !search_query.get_untracked().is_empty() {
                                    ev.prevent_default();
                                    clear_search();
                                }
                            }
                        />
                        {move || {
                            if !search_query.get().is_empty() {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-input-affix"
                                        aria-label="Clear search"
                                        title="Clear search"
                                        on:click=move |_| clear_search()
                                    >
                                        <Icon name=IconName::X class="af-icon--sm" />
                                    </button>
                                }
                                .into_any()
                            } else {
                                // No "/" hint chip: the top bar's palette trigger is the one
                                // search that advertises a key, so the two never read as twins.
                                ().into_any()
                            }
                        }}
                    </div>
                    <div class="af-v2-seg" role="group" aria-label="Filter library by type">
                        {kind_filters
                            .into_iter()
                            .map(|(k, label)| {
                                let k_str = k.to_string();
                                let k_click = k_str.clone();
                                let k_active = k_str.clone();
                                let k_pressed = k_str;
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if search_kind.get() == k_active {
                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                            } else {
                                                "af-v2-seg-btn"
                                            }
                                        }
                                        aria-pressed=move || (search_kind.get() == k_pressed).to_string()
                                        on:click=move |_| {
                                            search_kind.set(k_click.clone());
                                            let q = search_query.get_untracked();
                                            if !q.trim().is_empty() {
                                                trigger_search(q.clone(), k_click.clone());
                                            }
                                            push_search_workspace(q, k_click.clone());
                                        }
                                    >
                                        {label}
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>
                </div>

                {move || {
                    let q = search_query.get();
                    if q.trim().is_empty() {
                        return ().into_any();
                    }
                    let is_searching = search_loading.get();
                    let body = if is_searching {
                        view! { <ShelfSkeleton count=6 /> }.into_any()
                    } else if let Some(err) = search_error.get() {
                        view! { <Callout tone="warn" title="Search error" body=err /> }.into_any()
                    } else {
                        let items = search_results.get();
                        if items.is_empty() {
                            let q_for_requests = q.trim().to_string();
                            view! {
                                <EmptyState
                                    icon=IconName::Search
                                    title="No matching titles"
                                    hint="Try another title or filter, or ask for it in Requests."
                                >
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        on:click=move |_| clear_search()
                                    >
                                        "Clear search"
                                    </button>
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-tone="accent"
                                        on:click=move |_| {
                                            ctx.navigate(&format!(
                                                "/requests/search?q={}",
                                                encode_uri_component(&q_for_requests)
                                            ));
                                        }
                                    >
                                        <Icon name=IconName::Compass class="af-icon--sm" />
                                        <span>"Search in Requests"</span>
                                    </button>
                                </EmptyState>
                            }
                            .into_any()
                        } else {
                            let q_trimmed = q.trim().to_string();
                            let q_label = format!("Search Requests for \"{q_trimmed}\"");
                            let q_nav = q_trimmed;
                            view! {
                                <>
                                    <div class="mh-media-grid">
                                        {items
                                            .into_iter()
                                            .map(|item| view! { <MediaCard item=item /> })
                                            .collect_view()}
                                    </div>
                                    <div class="mh-search-requests-foot">
                                        <span class="mh-search-requests-hint">"Not finding it?"</span>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            on:click=move |_| {
                                                ctx.navigate(&format!(
                                                    "/requests/search?q={}",
                                                    encode_uri_component(&q_nav)
                                                ));
                                            }
                                        >
                                            <Icon name=IconName::Compass class="af-icon--sm" />
                                            <span>{q_label}</span>
                                        </button>
                                    </div>
                                </>
                            }
                            .into_any()
                        }
                    };
                    let head = if is_searching {
                        view! {
                            <ShelfHead
                                title=format!("Results for “{}”", q.trim())
                                meta="Searching…"
                            />
                        }
                        .into_any()
                    } else {
                        view! {
                            <ShelfHead
                                title=format!("Results for “{}”", q.trim())
                                count=search_results.with(Vec::len)
                            />
                        }
                        .into_any()
                    };
                    view! {
                        <section class="af-v2-section mh-search-results" aria-live="polite">
                            {head}
                            {body}
                        </section>
                    }
                    .into_any()
                }}
            </div>

            <div class=move || {
                if search_query.get().trim().is_empty() {
                    "mh-browse-shelves"
                } else {
                    "mh-browse-shelves mh-browse-shelves--under-search"
                }
            }>
                {move || {
                    if loading.get() && home_data.get().is_none() {
                        return view! {
                            <div class="af-v2-section" aria-busy="true">
                                <div class="af-v2-section-head">
                                    <span class="af-v2-skeleton mh-skeleton-line"></span>
                                </div>
                                <ShelfSkeleton wide=true count=3 />
                            </div>
                            <div class="af-v2-section" aria-busy="true">
                                <div class="af-v2-section-head">
                                    <span class="af-v2-skeleton mh-skeleton-line"></span>
                                </div>
                                <ShelfSkeleton count=6 />
                            </div>
                            <div class="af-v2-section" aria-busy="true">
                                <div class="af-v2-section-head">
                                    <span class="af-v2-skeleton mh-skeleton-line"></span>
                                </div>
                                <LiveSkeleton count=4 />
                            </div>
                        }
                        .into_any();
                    }

                    let Some(data) = home_data.get() else {
                        return view! {
                            <EmptyState
                                icon=IconName::Film
                                title="Library unavailable"
                                hint="Could not load your shows and movies right now."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| fetch_home()
                                >
                                    "Try again"
                                </button>
                            </EmptyState>
                        }
                        .into_any();
                    };

                    let active_kind = search_kind.get();
                    let is_filtered = !active_kind.is_empty();

                    let cw_items: Vec<MediaItem> = match active_kind.as_str() {
                        "movie" => data
                            .continue_watching
                            .into_iter()
                            .filter(|i| i.kind == MediaKind::Movie)
                            .collect(),
                        "series" => data
                            .continue_watching
                            .into_iter()
                            .filter(|i| matches!(i.kind, MediaKind::Series | MediaKind::Episode))
                            .collect(),
                        "live_tv" => data
                            .continue_watching
                            .into_iter()
                            .filter(|i| i.kind == MediaKind::LiveTv)
                            .collect(),
                        _ => data.continue_watching,
                    };

                    let show_movies = active_kind.is_empty() || active_kind == "movie";
                    let show_series = active_kind.is_empty() || active_kind == "series";
                    let show_live = active_kind.is_empty() || active_kind == "live_tv";

                    // Up next only holds episodes, so it follows the TV shows filter.
                    let up_next_items: Vec<MediaItem> = if show_series {
                        data.up_next
                    } else {
                        Vec::new()
                    };

                    let upcoming_items: Vec<UpcomingDrop> = match active_kind.as_str() {
                        "movie" => data
                            .upcoming_drops
                            .into_iter()
                            .filter(|u| u.kind == MediaKind::Movie)
                            .collect(),
                        "series" => data
                            .upcoming_drops
                            .into_iter()
                            .filter(|u| matches!(u.kind, MediaKind::Series | MediaKind::Episode))
                            .collect(),
                        "live_tv" => Vec::new(),
                        _ => data.upcoming_drops,
                    };

                    // An empty Continue watching only earns its "Nothing in progress" hint when
                    // Up next has nothing to pick up either.
                    let show_cw = !cw_items.is_empty() || (!is_filtered && up_next_items.is_empty());
                    let cw_count = cw_items.len();
                    let up_next_count = up_next_items.len();
                    let movies_count = data.recent_movies.len();
                    let shows_count = data.recent_shows.len();
                    let live_count = data.live_channels.len();
                    let upcoming_count = upcoming_items.len();

                    let any_visible_items = !cw_items.is_empty()
                        || !up_next_items.is_empty()
                        || (show_movies && !data.recent_movies.is_empty())
                        || (show_series && !data.recent_shows.is_empty())
                        || (show_live && !data.live_channels.is_empty())
                        || !upcoming_items.is_empty();

                    if is_filtered && !any_visible_items {
                        return view! {
                            <EmptyState
                                icon=IconName::Filter
                                title="Nothing matches this filter"
                                hint="Try showing all library items or pick another type."
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| reset_filter()
                                >
                                    "Show all"
                                </button>
                            </EmptyState>
                        }
                        .into_any();
                    }

                    view! {
                        <>
                            {show_cw.then(|| {
                                view! {
                                    <section class="af-v2-section">
                                        <ShelfHead
                                            title="Continue watching"
                                            count=cw_count
                                            rail_id="shelf-rail-cw"
                                        />
                                        {if cw_items.is_empty() {
                                            view! {
                                                <EmptyState
                                                    icon=IconName::Play
                                                    title="Nothing in progress"
                                                    hint="Movies and shows you start watching appear here."
                                                />
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <div id="shelf-rail-cw" class="mh-media-grid mh-media-grid--wide mh-shelf-rail-wide">
                                                    {cw_items
                                                        .into_iter()
                                                        .map(|item| view! { <MediaCard item=item wide=true direct_resume=true /> })
                                                        .collect_view()}
                                                </div>
                                            }
                                            .into_any()
                                        }}
                                    </section>
                                }
                            })}

                            {(!up_next_items.is_empty()).then(|| {
                                view! {
                                    <section class="af-v2-section">
                                        <ShelfHead
                                            title="Up next"
                                            count=up_next_count
                                            rail_id="shelf-rail-up-next"
                                        />
                                        <div id="shelf-rail-up-next" class="mh-media-grid mh-media-grid--wide mh-shelf-rail-wide">
                                            {up_next_items
                                                .into_iter()
                                                .map(|item| view! { <MediaCard item=item wide=true /> })
                                                .collect_view()}
                                        </div>
                                    </section>
                                }
                            })}

                            {show_movies.then(|| {
                                view! {
                                    <section class="af-v2-section">
                                        <ShelfHead
                                            title="Recently added movies"
                                            count=movies_count
                                            rail_id="shelf-rail-movies"
                                            link_label="See all"
                                            link_aria="See all recently added movies"
                                            link_href="/library/movies?sort=added"
                                        />
                                        {if data.recent_movies.is_empty() {
                                            view! {
                                                <EmptyState
                                                    icon=IconName::Film
                                                    title="No recent movies"
                                                    hint="New movies added to the library will show up here."
                                                />
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <div id="shelf-rail-movies" class="mh-shelf-rail mh-shelf-rail--posters">
                                                    {data
                                                        .recent_movies
                                                        .into_iter()
                                                        .map(|item| view! { <MediaCard item=item /> })
                                                        .collect_view()}
                                                </div>
                                            }
                                            .into_any()
                                        }}
                                    </section>
                                }
                            })}

                            {show_series.then(|| {
                                view! {
                                    <section class="af-v2-section">
                                        <ShelfHead
                                            title="Recently added TV shows"
                                            count=shows_count
                                            rail_id="shelf-rail-shows"
                                            link_label="See all"
                                            link_aria="See all recently added TV shows"
                                            link_href="/library/shows?sort=added"
                                        />
                                        {if data.recent_shows.is_empty() {
                                            view! {
                                                <EmptyState
                                                    icon=IconName::Tv
                                                    title="No recent TV shows"
                                                    hint="New series added to the library will show up here."
                                                />
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <div id="shelf-rail-shows" class="mh-shelf-rail mh-shelf-rail--posters">
                                                    {data
                                                        .recent_shows
                                                        .into_iter()
                                                        .map(|item| view! { <MediaCard item=item /> })
                                                        .collect_view()}
                                                </div>
                                            }
                                            .into_any()
                                        }}
                                    </section>
                                }
                            })}

                            {show_live.then(|| {
                                view! {
                                    <section class="af-v2-section">
                                        <ShelfHead
                                            title="Live TV"
                                            count=live_count
                                            rail_id="shelf-rail-live"
                                            secondary_link_label="Full TV Guide"
                                            on_secondary_link=go_epg
                                            link_label="Live TV chat"
                                            on_link=go_live
                                        />
                                        {if data.live_channels.is_empty() {
                                            view! {
                                                <EmptyState
                                                    icon=IconName::Radio
                                                    title="No Live TV channels"
                                                    hint="Available Live TV channels will appear here."
                                                />
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <div id="shelf-rail-live" class="mh-live-grid mh-shelf-rail-live">
                                                    {data
                                                        .live_channels
                                                        .into_iter()
                                                        .map(|item| view! { <LiveChannelCard item=item /> })
                                                        .collect_view()}
                                                </div>
                                            }
                                            .into_any()
                                        }}
                                    </section>
                                }
                            })}

                            {(!upcoming_items.is_empty()).then(|| {
                                view! {
                                    <section class="af-v2-section">
                                        <ShelfHead
                                            title="Coming soon"
                                            count=upcoming_count
                                            rail_id="shelf-rail-upcoming"
                                            link_label="Request a title"
                                            on_link=go_seerr
                                        />
                                        <div id="shelf-rail-upcoming" class="mh-shelf-rail mh-shelf-rail--upcoming">
                                            {upcoming_items
                                                .into_iter()
                                                .map(|drop_item| view! { <UpcomingDropCard drop_item=drop_item /> })
                                                .collect_view()}
                                        </div>
                                    </section>
                                }
                            })}
                        </>
                    }
                    .into_any()
                }}
            </div>

            <section class="af-v2-section" aria-label="Quick overview">
                <div class="af-v2-section-head">
                    <h2 class="af-v2-section-title">"Overview"</h2>
                </div>
                <div class="af-v2-strip">
                    <KpiTile
                        label="Media library"
                        value=jf_val
                        meta=jf_meta
                        tone=jf_tone
                        dot=true
                    />
                    <KpiTile
                        label="Requests"
                        value=seerr_val
                        meta=seerr_meta
                        tone=seerr_tone
                        dot=true
                        on_click=go_seerr
                    />
                    <KpiTile
                        label="Community chat"
                        value=chat_val
                        unit="messages"
                        meta=chat_meta
                        tone=chat_tone
                        dot=true
                        on_click=go_discuss
                    />
                    <KpiTile
                        label="Help & Fixes"
                        value=issues_val
                        unit="open"
                        meta=issues_meta
                        tone=issues_tone
                        dot=true
                        on_click=go_issues
                    />
                </div>
            </section>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::time_left_label;

    #[test]
    fn time_left_label_rounds_the_unwatched_share_of_the_runtime() {
        assert_eq!(time_left_label(54, 68.0), "17m left");
        assert_eq!(time_left_label(150, 20.0), "2h left");
        assert_eq!(time_left_label(166, 10.0), "2h 29m left");
        assert_eq!(time_left_label(54, 99.5), "");
        assert_eq!(time_left_label(54, 140.0), "");
    }
}
