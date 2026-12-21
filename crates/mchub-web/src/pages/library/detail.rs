//! Title Detail view (`/library/title/{id}`) for Movies, TV Series, and Collections.

use std::collections::{BTreeMap, HashSet};

use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use mchub_models::{
    is_safe_media_id, library_paths, EpisodeEntry, LibraryChildrenResponse, LibraryItem,
    LibrarySimilarResponse, MediaKind, PersonCredit, SeasonEntry, SeriesEpisodesResponse,
    TitleDetailResponse, TitleMediaSpecs, TitleTrailer, UserDataStatus,
};
use wasm_bindgen_futures::spawn_local;

use super::cards::{LibraryGridSkeleton, LibraryPosterCard};
use super::{
    format_air_date, format_ends_at, friendly_household_error, is_plain_primary_click,
    load_saved_library_kind, partial_progress_pct, peek_title_origin, pop_title_origin,
    remaining_runtime_minutes, watch_href,
};
use crate::api::{
    api_delete, api_put, format_runtime, get_json_cancellable, initials, RequestCanceler,
};
use crate::components::{
    resolve_remote_trailer_target, Callout, Chip, EmptyState, RemoteTrailerTarget,
};
use crate::icons::{Icon, IconName};

fn sort_seasons(mut list: Vec<SeasonEntry>) -> Vec<SeasonEntry> {
    list.sort_by_key(|s| (s.season_number == 0, s.season_number));
    list
}

fn is_series_detail(detail: &TitleDetailResponse) -> bool {
    detail.item_type.eq_ignore_ascii_case("series")
        || detail.kind == MediaKind::Series
        || !detail.seasons.is_empty()
}

fn is_collection_detail(detail: &TitleDetailResponse) -> bool {
    detail.item_type.eq_ignore_ascii_case("boxset")
}

fn safe_remote_trailer_url(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    trimmed.starts_with("https://").then_some(trimmed)
}

fn back_button_label(origin: Option<&str>) -> &'static str {
    let Some(path) = origin else {
        return "Back to Library";
    };
    let clean = path.split('?').next().unwrap_or(path).trim_end_matches('/');
    match clean {
        "" | "/" => "Back to Home",
        "/library/movies" => "Back to Movies",
        "/library/shows" => "Back to Shows",
        "/library/collections" => "Back to Collections",
        "/library/favorites" => "Back to Favorites",
        _ if clean.starts_with("/library/title/") => "Back",
        _ => "Back to Library",
    }
}

fn year_range_label(year: Option<u32>, end_year: Option<u32>) -> Option<String> {
    let start = year?;
    match end_year {
        Some(end) if end > start => Some(format!("{start}–{end}")),
        _ => Some(start.to_string()),
    }
}

fn media_specs_rows(specs: &TitleMediaSpecs) -> Vec<(&'static str, String)> {
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    if let Some(res) = specs
        .resolution
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.push(("Resolution", res.to_string()));
    }
    if let Some(hdr) = specs
        .hdr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.push(("HDR", hdr.to_string()));
    }
    if let Some(video) = specs
        .video_codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.push(("Video", video.to_string()));
    }
    let audio = match (
        specs
            .audio_codec
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        specs
            .audio_channels
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        (Some(codec), Some(ch)) => Some(format!("{codec} · {ch}")),
        (Some(codec), None) => Some(codec.to_string()),
        (None, Some(ch)) => Some(ch.to_string()),
        (None, None) => None,
    };
    if let Some(audio_val) = audio {
        rows.push(("Audio", audio_val));
    }
    if !specs.subtitle_languages.is_empty() {
        rows.push(("Subtitles", specs.subtitle_languages.join(", ")));
    }
    if let Some(container) = specs
        .container
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.push(("Format", container.to_uppercase()));
    }
    if specs.version_count > 1 {
        rows.push(("Versions", format!("{} versions", specs.version_count)));
    }
    rows
}

fn grouped_crew(crew: &[PersonCredit]) -> Vec<(String, Vec<String>)> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for person in crew {
        let name = person.name.trim();
        if name.is_empty() {
            continue;
        }
        let label = person
            .role
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let k = person.kind.trim();
                if k.is_empty() {
                    "Crew"
                } else {
                    k
                }
            })
            .to_string();
        if !groups.contains_key(&label) {
            order.push(label.clone());
        }
        let names = groups.entry(label).or_default();
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    }
    order
        .into_iter()
        .filter_map(|k| groups.remove(&k).map(|v| (k, v)))
        .collect()
}

fn set_document_title(title: &str) {
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        doc.set_title(title);
    }
}

fn scroll_to_top() {
    if let Some(window) = web_sys::window() {
        window.scroll_to_with_x_and_y(0.0, 0.0);
    }
}

#[component]
fn CastCard(person: PersonCredit) -> impl IntoView {
    let img_failed = RwSignal::new(false);
    let name = person.name.clone();
    let name_title = name.clone();
    let alt = name.clone();
    let fallback_initials = initials(&name);
    let role = person
        .role
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let role_title = role.clone();

    let src = person
        .image_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);

    view! {
        <article class="mh-cast-card">
            <div class="mh-cast-photo">
                {move || match (&src, img_failed.get()) {
                    (Some(url), false) => view! {
                        <img
                            class="mh-cast-img"
                            src=url.clone()
                            alt=alt.clone()
                            loading="lazy"
                            on:error=move |_| img_failed.set(true)
                        />
                    }
                    .into_any(),
                    _ => view! {
                        <span class="mh-cast-initials" aria-hidden="true">
                            {fallback_initials.clone()}
                        </span>
                    }
                    .into_any(),
                }}
            </div>
            <div class="mh-cast-copy">
                <div class="mh-cast-name" title=name_title>{name}</div>
                {role.map(|r| view! {
                    <div class="mh-cast-role" title=role_title.unwrap_or_default()>{r}</div>
                })}
            </div>
        </article>
    }
}

#[component]
fn EpisodeRow(
    episode: EpisodeEntry,
    highlighted: bool,
    busy: Signal<bool>,
    on_toggle_played: Callback<EpisodeEntry>,
) -> impl IntoView {
    let ctx = crate::app();
    let img_failed = RwSignal::new(false);

    let ep_id = episode.id.clone();
    let safe_id = is_safe_media_id(&ep_id);
    let playable = safe_id && !episode.is_missing && !episode.is_unaired;
    let resume_ticks = episode.user_data.resume_position_ticks;
    let play_href = watch_href(&ep_id, resume_ticks);
    let is_resumable = resume_ticks > 0 && !episode.user_data.played;

    let number_label = match (episode.season_number, episode.episode_number) {
        (Some(s), Some(e)) => format!("S{s}E{e}"),
        (None, Some(e)) => format!("E{e}"),
        _ => String::new(),
    };
    let ep_title = episode.title.clone();

    let src = episode
        .image_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);

    let progress = partial_progress_pct(
        episode.user_data.played,
        episode.user_data.played_percentage,
        episode.user_data.resume_position_ticks,
        episode.runtime_ticks,
    );

    let runtime_text = episode
        .runtime_minutes
        .filter(|&m| m > 0)
        .map(format_runtime)
        .filter(|s| !s.is_empty());
    let air_date = episode.premiere_date.as_deref().and_then(format_air_date);
    let rating = episode
        .community_rating
        .filter(|&r| r.is_finite() && r > 0.0);
    let overview = episode
        .overview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let is_played = episode.user_data.played;
    let is_missing = episode.is_missing;
    let is_unaired = episode.is_unaired;

    let row_cls = if highlighted {
        "mh-episode-row mh-episode-row--highlight"
    } else {
        "mh-episode-row"
    };

    let ep_for_toggle = episode.clone();
    let watch_aria = if is_resumable {
        format!("Resume {ep_title}")
    } else {
        format!("Play {ep_title}")
    };
    let toggle_aria = format!("Watched: {ep_title}");

    let thumb_number_label = number_label.clone();
    let thumb_content = view! {
        <div class="mh-episode-thumb">
            {move || match (&src, img_failed.get()) {
                (Some(url), false) => view! {
                    <img
                        class="mh-poster-img"
                        src=url.clone()
                        alt=""
                        loading="lazy"
                        on:error=move |_| img_failed.set(true)
                    />
                }
                .into_any(),
                _ => view! {
                    <div class="mh-poster-fallback" aria-hidden="true">
                        <Icon name=IconName::Tv class="af-icon--sm" />
                        {(!thumb_number_label.is_empty()).then(|| view! {
                            <span>{thumb_number_label.clone()}</span>
                        })}
                    </div>
                }
                .into_any(),
            }}
            {playable.then(|| view! {
                <span class="mh-episode-thumb-play" aria-hidden="true">
                    <Icon name=IconName::Play class="af-icon--sm" />
                </span>
            })}
            {progress.map(|p| view! {
                <span
                    class="mh-poster-progress"
                    role="progressbar"
                    aria-label="Episode progress"
                    aria-valuemin="0"
                    aria-valuemax="100"
                    aria-valuenow=format!("{p:.0}")
                >
                    <span class="mh-poster-progress-fill" style:width=format!("{p:.1}%")></span>
                </span>
            })}
        </div>
    };

    let nav_thumb_href = play_href.clone();
    let nav_btn_href = play_href.clone();

    view! {
        <article class=row_cls>
            {if playable {
                view! {
                    <a
                        class="mh-episode-thumb-link"
                        href=play_href.clone()
                        tabindex="-1"
                        aria-hidden="true"
                        on:click=move |ev| {
                            if is_plain_primary_click(&ev) {
                                ev.prevent_default();
                                ctx.navigate(&nav_thumb_href);
                            }
                        }
                    >
                        {thumb_content}
                    </a>
                }
                .into_any()
            } else {
                view! {
                    <div
                        class="mh-episode-thumb-link mh-episode-thumb-link--disabled"
                        aria-hidden="true"
                    >
                        {thumb_content}
                    </div>
                }
                .into_any()
            }}

            <div class="mh-episode-body">
                <div class="mh-episode-title-row">
                    <h3 class="mh-episode-title">
                        {(!number_label.is_empty()).then(|| view! {
                            <>
                                <span class="mh-episode-num">{number_label}</span>
                                " "
                            </>
                        })}
                        <span>{ep_title}</span>
                    </h3>
                    {is_missing.then(|| view! {
                        <Chip tone="bad" xs=true>"Not available"</Chip>
                    })}
                    {is_unaired.then(|| view! {
                        <Chip tone="warn" xs=true>"Upcoming"</Chip>
                    })}
                </div>

                {(runtime_text.is_some() || air_date.is_some() || rating.is_some()).then(|| {
                    view! {
                        <div class="mh-episode-meta">
                            {runtime_text.map(|rt| view! { <span>{rt}</span> })}
                            {air_date.map(|d| view! { <span>{d}</span> })}
                            {rating.map(|r| view! {
                                <span class="mh-episode-rating" title=format!("Rated {r:.1} out of 10")>
                                    <Icon name=IconName::Star class="af-icon--sm" />
                                    <span class="af-sr-only">"Rated "</span>
                                    <span>{format!("{r:.1}")}</span>
                                </span>
                            })}
                        </div>
                    }
                })}

                {overview.map(|ov| view! {
                    <p class="mh-episode-overview">{ov}</p>
                })}
            </div>

            <div class="mh-episode-actions">
                {playable.then(|| {
                    let play_text = if is_resumable { "Resume" } else { "Play" };
                    view! {
                        <a
                            class="af-v2-btn af-v2-btn--sm mh-episode-play-btn"
                            data-tone="accent"
                            href=play_href
                            aria-label=watch_aria
                            on:click=move |ev| {
                                if is_plain_primary_click(&ev) {
                                    ev.prevent_default();
                                    ctx.navigate(&nav_btn_href);
                                }
                            }
                        >
                            <Icon name=IconName::Play class="af-icon--sm" />
                            <span>{play_text}</span>
                        </a>
                    }
                })}

                {(safe_id && !is_missing && !is_unaired).then(|| {
                    let ep_click = ep_for_toggle.clone();
                    view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mh-episode-watched-btn"
                            data-tone=is_played.then_some("ok")
                            aria-pressed=is_played.to_string()
                            aria-label=toggle_aria
                            title=if is_played { "Watched — select to mark unwatched" } else { "Mark watched" }
                            aria-disabled=move || busy.get().to_string()
                            on:click=move |_| {
                                if !busy.get_untracked() {
                                    on_toggle_played.run(ep_click.clone());
                                }
                            }
                        >
                            // One check glyph in both states; the watched tint carries the state.
                            <Icon name=IconName::Check class="af-icon--sm" />
                        </button>
                    }
                })}
            </div>
        </article>
    }
}

#[component]
fn TitleDetailSkeleton() -> impl IntoView {
    view! {
        <div class="mh-title-skeleton" aria-hidden="true">
            <div class="af-v2-panel mh-title-hero">
                <div class="af-v2-skeleton mh-title-backdrop-skeleton"></div>
                <div class="mh-title-header">
                    <div class="af-v2-skeleton mh-title-poster-skeleton"></div>
                    <div class="mh-title-info">
                        <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--title"></span>
                        <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--meta"></span>
                        <span class="af-v2-skeleton mh-title-overview-skeleton"></span>
                        <div class="mh-title-actions">
                            <span class="af-v2-skeleton mh-title-btn-skeleton"></span>
                            <span class="af-v2-skeleton mh-title-btn-skeleton"></span>
                            <span class="af-v2-skeleton mh-title-btn-skeleton"></span>
                        </div>
                    </div>
                </div>
            </div>
        </div>
    }
}

#[component]
pub fn TitleDetailView(
    item_id: Signal<String>,
    season_param: Signal<Option<String>>,
) -> impl IntoView {
    let ctx = crate::app();
    let tube_available = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|x| x.tube.enabled && x.tube.allowed))
    });

    let detail = RwSignal::new(None::<TitleDetailResponse>);
    let loading = RwSignal::new(true);
    let load_error = RwSignal::new(None::<String>);

    let backdrop_failed = RwSignal::new(false);
    let poster_failed = RwSignal::new(false);

    // Optimistic favorite / watched states synced from loaded detail (fine-grained so toggling
    // never rebuilds the hero, images, or episode list DOM).
    let is_favorite = RwSignal::new(false);
    let is_played = RwSignal::new(false);
    let play_item_id_sig = RwSignal::new(None::<String>);
    let play_resume_ticks_sig = RwSignal::new(0i64);
    let play_label_sig = RwSignal::new(String::from("Play"));
    let fav_busy = RwSignal::new(false);
    let played_busy = RwSignal::new(false);

    // Series season & episode picker state.
    let seasons = RwSignal::new(Vec::<SeasonEntry>::new());
    let active_season_id = RwSignal::new(None::<String>);
    let episodes = RwSignal::new(Vec::<EpisodeEntry>::new());
    let episodes_loading = RwSignal::new(false);
    let episodes_error = RwSignal::new(None::<String>);
    let season_played_busy = RwSignal::new(false);
    let episode_busy_ids = RwSignal::new(HashSet::<String>::new());

    // Collection contents state.
    let children_items = RwSignal::new(Vec::<LibraryItem>::new());
    let children_loading = RwSignal::new(false);
    let children_error = RwSignal::new(None::<String>);

    // Similar titles shelf state.
    let similar_items = RwSignal::new(Vec::<LibraryItem>::new());
    let similar_loading = RwSignal::new(false);

    // Monotonic sequence counters & cancellable request controllers.
    let detail_seq = RwSignal::new(0u64);
    let episodes_seq = RwSignal::new(0u64);
    let children_seq = RwSignal::new(0u64);
    let similar_seq = RwSignal::new(0u64);

    let detail_canceler = StoredValue::new_local(RequestCanceler::new());
    let episodes_canceler = StoredValue::new_local(RequestCanceler::new());
    let children_canceler = StoredValue::new_local(RequestCanceler::new());
    let similar_canceler = StoredValue::new_local(RequestCanceler::new());
    let heading_ref = NodeRef::<leptos::html::H1>::new();
    let heading_focus_timer = StoredValue::new_local(Option::<Timeout>::None);

    // Live minute clock tick so "Ends at ..." stays up to date while viewing the page.
    let clock_tick = RwSignal::new(0u64);
    let clock_interval = StoredValue::new_local(Some(Interval::new(30_000, move || {
        let _ = clock_tick.try_update(|n| *n = n.wrapping_add(1));
    })));

    on_cleanup(move || {
        let _ = detail_canceler.try_with_value(RequestCanceler::abort);
        let _ = episodes_canceler.try_with_value(RequestCanceler::abort);
        let _ = children_canceler.try_with_value(RequestCanceler::abort);
        let _ = similar_canceler.try_with_value(RequestCanceler::abort);
        let _ = heading_focus_timer.try_update_value(|slot| {
            slot.take();
        });
        let _ = clock_interval.try_update_value(|slot| {
            slot.take();
        });
        set_document_title("Library — McHub");
    });

    let fetch_episodes = move |series_id: String, requested_season: Option<String>| {
        if !is_safe_media_id(&series_id) {
            return;
        }
        let Some(prev) = episodes_seq.try_get_untracked() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = episodes_seq.try_set(seq);
        let _ = episodes_loading.try_set(true);
        let _ = episodes_error.try_set(None);
        if let Some(ref sid) = requested_season {
            let _ = active_season_id.try_set(Some(sid.clone()));
        }

        let Some(canceler) = episodes_canceler.try_get_value() else {
            return;
        };
        let url = library_paths::item_episodes(&series_id, requested_season.as_deref());
        spawn_local(async move {
            let outcome = get_json_cancellable::<SeriesEpisodesResponse>(&url, &canceler).await;
            if episodes_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match outcome {
                Some(Ok(resp)) => {
                    if !resp.seasons.is_empty() {
                        let _ = seasons.try_set(sort_seasons(resp.seasons));
                    }
                    let _ = active_season_id.try_set(resp.active_season_id);
                    let _ = episodes.try_set(resp.episodes);
                    let _ = episodes_error.try_set(None);
                    let _ = episodes_loading.try_set(false);
                }
                Some(Err(err)) => {
                    let _ = episodes_error.try_set(Some(friendly_household_error(&err)));
                    let _ = episodes_loading.try_set(false);
                }
                None => {}
            }
        });
    };

    let fetch_children = move |parent_id: String| {
        if !is_safe_media_id(&parent_id) {
            return;
        }
        let Some(prev) = children_seq.try_get_untracked() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = children_seq.try_set(seq);
        let _ = children_loading.try_set(true);
        let _ = children_error.try_set(None);

        let Some(canceler) = children_canceler.try_get_value() else {
            return;
        };
        let url = library_paths::item_children(&parent_id);
        spawn_local(async move {
            let outcome = get_json_cancellable::<LibraryChildrenResponse>(&url, &canceler).await;
            if children_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match outcome {
                Some(Ok(resp)) => {
                    let _ = children_items.try_set(resp.items);
                    let _ = children_error.try_set(None);
                    let _ = children_loading.try_set(false);
                }
                Some(Err(err)) => {
                    let _ = children_error.try_set(Some(friendly_household_error(&err)));
                    let _ = children_loading.try_set(false);
                }
                None => {}
            }
        });
    };

    let fetch_similar = move |target_id: String| {
        if !is_safe_media_id(&target_id) {
            return;
        }
        let Some(prev) = similar_seq.try_get_untracked() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = similar_seq.try_set(seq);
        let _ = similar_loading.try_set(true);

        let Some(canceler) = similar_canceler.try_get_value() else {
            return;
        };
        let url = library_paths::item_similar(&target_id);
        spawn_local(async move {
            let outcome = get_json_cancellable::<LibrarySimilarResponse>(&url, &canceler).await;
            if similar_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match outcome {
                Some(Ok(resp)) => {
                    let _ = similar_items.try_set(resp.items);
                }
                Some(Err(_)) => {
                    let _ = similar_items.try_set(Vec::new());
                }
                None => {}
            }
            let _ = similar_loading.try_set(false);
        });
    };

    let fetch_detail = move |req_id: String, initial_season_hint: Option<String>| {
        if !is_safe_media_id(&req_id) {
            return;
        }
        let Some(prev) = detail_seq.try_get_untracked() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = detail_seq.try_set(seq);

        let _ = episodes_canceler.try_with_value(RequestCanceler::abort);
        let _ = children_canceler.try_with_value(RequestCanceler::abort);
        let _ = similar_canceler.try_with_value(RequestCanceler::abort);

        let _ = detail.try_set(None);
        let _ = play_item_id_sig.try_set(None);
        let _ = play_resume_ticks_sig.try_set(0);
        let _ = play_label_sig.try_set(String::new());
        let _ = loading.try_set(true);
        let _ = load_error.try_set(None);
        let _ = backdrop_failed.try_set(false);
        let _ = poster_failed.try_set(false);
        let _ = fav_busy.try_set(false);
        let _ = played_busy.try_set(false);
        let _ = season_played_busy.try_set(false);
        let _ = episode_busy_ids.try_set(HashSet::new());
        let _ = seasons.try_set(Vec::new());
        let _ = active_season_id.try_set(None);
        let _ = episodes.try_set(Vec::new());
        let _ = episodes_loading.try_set(false);
        let _ = episodes_error.try_set(None);
        let _ = children_items.try_set(Vec::new());
        let _ = children_loading.try_set(false);
        let _ = children_error.try_set(None);
        let _ = similar_items.try_set(Vec::new());
        let _ = similar_loading.try_set(false);

        let Some(canceler) = detail_canceler.try_get_value() else {
            return;
        };
        let url = library_paths::item_detail(&req_id);
        spawn_local(async move {
            let outcome = get_json_cancellable::<TitleDetailResponse>(&url, &canceler).await;
            if detail_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match outcome {
                Some(Ok(resp)) => {
                    let canonical_id = resp.id.clone();
                    let series_flag = is_series_detail(&resp);
                    let collection_flag = is_collection_detail(&resp);
                    let resolved_season = resp.resolved_season_id.clone();
                    let sorted_seasons = sort_seasons(resp.seasons.clone());

                    let initial_play_label = resp
                        .play_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            if resp.play_resume_ticks > 0 {
                                "Resume".to_string()
                            } else {
                                "Play".to_string()
                            }
                        });

                    let page_title = format!("{} — McHub", resp.title);
                    let initial_play_item = resp
                        .play_item_id
                        .as_deref()
                        .filter(|id| is_safe_media_id(id))
                        .map(str::to_string);
                    let _ = is_favorite.try_set(resp.user_data.is_favorite);
                    let _ = is_played.try_set(resp.user_data.played);
                    let _ = play_item_id_sig.try_set(initial_play_item);
                    let _ = play_resume_ticks_sig.try_set(resp.play_resume_ticks);
                    let _ = play_label_sig.try_set(initial_play_label);
                    let _ = seasons.try_set(sorted_seasons);
                    let _ = detail.try_set(Some(resp));
                    let _ = load_error.try_set(None);
                    let _ = loading.try_set(false);
                    set_document_title(&page_title);
                    let timer = Timeout::new(0, move || {
                        if let Some(el) = heading_ref.try_get_untracked().flatten() {
                            let _ = el.focus();
                        }
                    });
                    let _ = heading_focus_timer.try_set_value(Some(timer));

                    if series_flag {
                        let pick_season = initial_season_hint.or(resolved_season);
                        fetch_episodes(canonical_id.clone(), pick_season);
                    } else if collection_flag {
                        fetch_children(canonical_id.clone());
                    }
                    fetch_similar(canonical_id);
                }
                Some(Err(err)) => {
                    let _ = load_error.try_set(Some(friendly_household_error(&err)));
                    let _ = loading.try_set(false);
                }
                None => {}
            }
        });
    };

    // Fetch detail whenever the route item ID changes.
    Effect::new(move |_| {
        let id = item_id.get();
        if id.is_empty() {
            return;
        }
        scroll_to_top();
        let hint = season_param.get_untracked();
        fetch_detail(id, hint);
    });

    // React to external `?season={sid}` URL updates on the same Series (e.g. Back/Forward).
    Effect::new(move |_| {
        let Some(sid) = season_param.get() else {
            return;
        };
        let Some(d) = detail.get_untracked() else {
            return;
        };
        if !is_series_detail(&d) {
            return;
        }
        if active_season_id.get_untracked().as_deref() == Some(sid.as_str()) {
            return;
        }
        fetch_episodes(d.id, Some(sid));
    });

    // Refresh on WebSocket reconnect / resync epoch.
    let initial_resync = ctx.resync_epoch.get_untracked();
    let last_resync = RwSignal::new(initial_resync);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync.get_untracked() {
            return;
        }
        last_resync.set(epoch);
        let id = item_id.get_untracked();
        if !id.is_empty() {
            let sid = active_season_id
                .get_untracked()
                .or_else(|| season_param.get_untracked());
            fetch_detail(id, sid);
        }
    });

    let toggle_favorite = move |_| {
        if fav_busy.try_get_untracked().unwrap_or(true) {
            return;
        }
        let Some(canonical_id) = detail
            .try_with_untracked(|opt| opt.as_ref().map(|d| d.id.clone()))
            .flatten()
        else {
            return;
        };
        if !is_safe_media_id(&canonical_id) {
            return;
        }
        let Some(req_seq) = detail_seq.try_get_untracked() else {
            return;
        };
        let prev = is_favorite.get_untracked();
        let next = !prev;
        let _ = fav_busy.try_set(true);
        let _ = is_favorite.try_set(next);

        let path = library_paths::item_favorite(&canonical_id);
        spawn_local(async move {
            let res = if next {
                api_put::<serde_json::Value, UserDataStatus>(&path, &serde_json::json!({})).await
            } else {
                api_delete::<UserDataStatus>(&path).await
            };
            if detail_seq.try_get_untracked() != Some(req_seq) {
                return;
            }
            match res {
                Ok(status) => {
                    let _ = is_favorite.try_set(status.is_favorite);
                }
                Err(err) => {
                    let _ = is_favorite.try_set(prev);
                    ctx.show_toast("bad", friendly_household_error(&err));
                }
            }
            let _ = fav_busy.try_set(false);
        });
    };

    let refresh_series_play_cta = move |series_id: String, req_seq: u64| {
        if !is_safe_media_id(&series_id) {
            return;
        }
        let url = library_paths::item_detail(&series_id);
        spawn_local(async move {
            let Ok(resp) = crate::api::api_get::<TitleDetailResponse>(&url).await else {
                return;
            };
            if detail_seq.try_get_untracked() != Some(req_seq) {
                return;
            }
            let next_play_item = resp
                .play_item_id
                .as_deref()
                .filter(|id| is_safe_media_id(id))
                .map(str::to_string);
            let next_label = resp
                .play_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if resp.play_resume_ticks > 0 {
                        "Resume".to_string()
                    } else {
                        "Play".to_string()
                    }
                });
            let _ = is_played.try_set(resp.user_data.played);
            let _ = play_item_id_sig.try_set(next_play_item);
            let _ = play_resume_ticks_sig.try_set(resp.play_resume_ticks);
            let _ = play_label_sig.try_set(next_label);
        });
    };

    let toggle_played = move |_| {
        if played_busy.try_get_untracked().unwrap_or(true) {
            return;
        }
        let Some((canonical_id, series_flag)) = detail
            .try_with_untracked(|opt| opt.as_ref().map(|d| (d.id.clone(), is_series_detail(d))))
            .flatten()
        else {
            return;
        };
        if !is_safe_media_id(&canonical_id) {
            return;
        }
        let Some(req_seq) = detail_seq.try_get_untracked() else {
            return;
        };
        let prev = is_played.get_untracked();
        let next = !prev;
        let _ = played_busy.try_set(true);
        let _ = is_played.try_set(next);

        let path = library_paths::item_played(&canonical_id);
        spawn_local(async move {
            let res = if next {
                api_put::<serde_json::Value, UserDataStatus>(&path, &serde_json::json!({})).await
            } else {
                api_delete::<UserDataStatus>(&path).await
            };
            if detail_seq.try_get_untracked() != Some(req_seq) {
                return;
            }
            match res {
                Ok(status) => {
                    let _ = is_played.try_set(status.played);
                    if !series_flag {
                        let _ = play_resume_ticks_sig.try_set(status.resume_position_ticks);
                        if status.played || status.resume_position_ticks <= 0 {
                            let _ = play_label_sig.try_set("Play".to_string());
                        }
                    } else {
                        let current_season = active_season_id.try_get_untracked().flatten();
                        fetch_episodes(canonical_id.clone(), current_season);
                        refresh_series_play_cta(canonical_id, req_seq);
                    }
                }
                Err(err) => {
                    let _ = is_played.try_set(prev);
                    ctx.show_toast("bad", friendly_household_error(&err));
                }
            }
            let _ = played_busy.try_set(false);
        });
    };

    let active_season_has_playable = Memo::new(move |_| {
        episodes.with(|ep_list| ep_list.iter().any(|e| !e.is_missing && !e.is_unaired))
    });

    let active_season_is_watched = Memo::new(move |_| {
        let ep_list = episodes.get();
        let playable_eps: Vec<&EpisodeEntry> = ep_list
            .iter()
            .filter(|e| !e.is_missing && !e.is_unaired)
            .collect();
        if !playable_eps.is_empty() {
            return playable_eps.iter().all(|e| e.user_data.played);
        }
        let Some(sid) = active_season_id.get() else {
            return false;
        };
        seasons.with(|list| list.iter().find(|s| s.id == sid).is_some_and(|s| s.played))
    });

    let toggle_season_played = move |_| {
        if season_played_busy.try_get_untracked().unwrap_or(true) {
            return;
        }
        let Some(sid) = active_season_id.get_untracked() else {
            return;
        };
        if !is_safe_media_id(&sid) {
            return;
        }
        let Some(series_id) = detail
            .try_with_untracked(|opt| opt.as_ref().map(|d| d.id.clone()))
            .flatten()
        else {
            return;
        };
        let Some(req_seq) = detail_seq.try_get_untracked() else {
            return;
        };
        let mark_watched = !active_season_is_watched.get_untracked();
        let _ = season_played_busy.try_set(true);

        let path = library_paths::item_played(&sid);
        spawn_local(async move {
            let res = if mark_watched {
                api_put::<serde_json::Value, UserDataStatus>(&path, &serde_json::json!({})).await
            } else {
                api_delete::<UserDataStatus>(&path).await
            };
            if detail_seq.try_get_untracked() != Some(req_seq) {
                return;
            }
            match res {
                Ok(_) => {
                    ctx.show_toast(
                        "ok",
                        if mark_watched {
                            "Marked season as watched."
                        } else {
                            "Marked season as unwatched."
                        },
                    );
                    let cur_season = active_season_id.try_get_untracked().flatten().or(Some(sid));
                    fetch_episodes(series_id.clone(), cur_season);
                    refresh_series_play_cta(series_id, req_seq);
                }
                Err(err) => {
                    ctx.show_toast("bad", friendly_household_error(&err));
                }
            }
            let _ = season_played_busy.try_set(false);
        });
    };

    let toggle_episode_played = Callback::new(move |ep: EpisodeEntry| {
        let ep_id = ep.id.clone();
        if !is_safe_media_id(&ep_id) {
            return;
        }
        if episode_busy_ids
            .try_with_untracked(|set| set.contains(&ep_id))
            .unwrap_or(true)
        {
            return;
        }
        let Some(req_seq) = detail_seq.try_get_untracked() else {
            return;
        };
        let ep_seq_snapshot = episodes_seq.try_get_untracked();
        let series_id_for_cta = detail
            .try_with_untracked(|opt| opt.as_ref().map(|d| d.id.clone()))
            .flatten();
        let prev_user_data = ep.user_data.clone();
        let next_played = !prev_user_data.played;
        let current_sid = active_season_id.get_untracked();

        let _ = episode_busy_ids.try_update(|set| {
            set.insert(ep_id.clone());
        });
        let _ = episodes.try_update(|list| {
            if let Some(entry) = list.iter_mut().find(|e| e.id == ep_id) {
                entry.user_data.played = next_played;
                if next_played {
                    entry.user_data.resume_position_ticks = 0;
                    entry.user_data.played_percentage = Some(100.0);
                } else {
                    entry.user_data.played_percentage = None;
                }
            }
        });

        let path = library_paths::item_played(&ep_id);
        spawn_local(async move {
            let res = if next_played {
                api_put::<serde_json::Value, UserDataStatus>(&path, &serde_json::json!({})).await
            } else {
                api_delete::<UserDataStatus>(&path).await
            };
            if detail_seq.try_get_untracked() != Some(req_seq) {
                return;
            }
            match res {
                Ok(updated) => {
                    let same_season_loaded = episodes_seq.try_get_untracked() == ep_seq_snapshot
                        && current_sid.as_deref().is_some_and(|sid| {
                            active_season_id.try_get_untracked().flatten().as_deref() == Some(sid)
                        });
                    if same_season_loaded {
                        let _ = episodes.try_update(|list| {
                            if let Some(entry) = list.iter_mut().find(|e| e.id == ep_id) {
                                entry.user_data = updated;
                            }
                        });
                        if let Some(sid) = current_sid {
                            let (playable_count, remaining_unplayed) = episodes
                                .try_with_untracked(|list| {
                                    let playable = list
                                        .iter()
                                        .filter(|e| !e.is_missing && !e.is_unaired)
                                        .count();
                                    let unplayed = list
                                        .iter()
                                        .filter(|e| {
                                            !e.is_missing && !e.is_unaired && !e.user_data.played
                                        })
                                        .count()
                                        as u32;
                                    (playable, unplayed)
                                })
                                .unwrap_or((0, 0));
                            let _ = seasons.try_update(|list| {
                                if let Some(season) = list.iter_mut().find(|s| s.id == sid) {
                                    season.unplayed_count = Some(remaining_unplayed);
                                    season.played = playable_count > 0 && remaining_unplayed == 0;
                                }
                            });
                        }
                    }
                    if let Some(series_id) = series_id_for_cta {
                        refresh_series_play_cta(series_id, req_seq);
                    }
                }
                Err(err) => {
                    if episodes_seq.try_get_untracked() == ep_seq_snapshot {
                        let _ = episodes.try_update(|list| {
                            if let Some(entry) = list.iter_mut().find(|e| e.id == ep_id) {
                                entry.user_data = prev_user_data;
                            }
                        });
                    }
                    ctx.show_toast("bad", friendly_household_error(&err));
                }
            }
            let _ = episode_busy_ids.try_update(|set| {
                set.remove(&ep_id);
            });
        });
    });

    let go_back = move |_| {
        if let Some(origin) = pop_title_origin() {
            if let Some(history) = web_sys::window()
                .and_then(|w| w.history().ok())
                .filter(|h| h.length().is_ok_and(|len| len > 1))
            {
                if history.back().is_ok() {
                    return;
                }
            }
            ctx.navigate(&origin);
            return;
        }
        ctx.navigate(load_saved_library_kind().path());
    };

    let back_label = move || {
        let _ = item_id.get();
        let origin = peek_title_origin();
        back_button_label(origin.as_deref())
    };

    view! {
        <section class="af-page mh-title-page" data-ui="v2" aria-label="Title details">
            <div class="mh-title-nav-row">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-title-back-btn"
                    data-variant="ghost"
                    on:click=go_back
                >
                    <Icon name=IconName::ArrowLeft class="af-icon--sm" />
                    <span>{back_label}</span>
                </button>
            </div>

            {move || {
                if let Some(err) = load_error.get() {
                    return view! {
                        <Callout
                            tone="bad"
                            title="Couldn't load this title"
                            body=err
                        >
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| {
                                    let id = item_id.get_untracked();
                                    let hint = season_param.get_untracked();
                                    fetch_detail(id, hint);
                                }
                            >
                                "Retry"
                            </button>
                        </Callout>
                    }
                    .into_any();
                }

                if loading.get() || detail.with(Option::is_none) {
                    return view! { <TitleDetailSkeleton /> }.into_any();
                }

                let Some(d) = detail.get() else {
                    return ().into_any();
                };

                let series_mode = is_series_detail(&d);
                let collection_mode = is_collection_detail(&d);

                let backdrop_src = d
                    .backdrop_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let poster_src = d
                    .image_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);

                let fallback_icon = if collection_mode {
                    IconName::LayoutGrid
                } else if series_mode {
                    IconName::Tv
                } else {
                    IconName::Film
                };
                let fallback_label = if collection_mode {
                    "Collection"
                } else if series_mode {
                    "TV Show"
                } else {
                    "Movie"
                };

                let eyebrow = {
                    let mut parts: Vec<String> = vec![fallback_label.to_string()];
                    if collection_mode {
                        if let Some(cnt) = d.child_count {
                            let noun = if cnt == 1 { "title" } else { "titles" };
                            parts.push(format!("{cnt} {noun}"));
                        }
                    } else if !series_mode {
                        if let Some(studio) = d
                            .studios
                            .first()
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty())
                        {
                            parts.push(studio.to_string());
                        }
                    }
                    parts.join(" · ")
                };

                let year_label = if collection_mode {
                    None
                } else {
                    year_range_label(d.year, d.end_year)
                };
                let official_rating = if collection_mode {
                    None
                } else {
                    d.official_rating
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };
                let community_rating = if collection_mode {
                    None
                } else {
                    d.community_rating.filter(|&r| r.is_finite() && r > 0.0)
                };
                let critic_rating = if collection_mode {
                    None
                } else {
                    d.critic_rating.filter(|&r| r.is_finite() && r > 0.0)
                };
                let season_count_label = if series_mode {
                    let regular_seasons = d.seasons.iter().filter(|s| s.season_number > 0).count();
                    let count = if regular_seasons > 0 {
                        regular_seasons
                    } else {
                        d.seasons.len()
                    };
                    (count > 0).then(|| {
                        if count == 1 {
                            "1 season".to_string()
                        } else {
                            format!("{count} seasons")
                        }
                    })
                } else {
                    None
                };
                let runtime_text = if series_mode || collection_mode {
                    None
                } else {
                    d.runtime_minutes
                        .filter(|&m| m > 0)
                        .map(format_runtime)
                        .filter(|s| !s.is_empty())
                };

                let runtime_mins_raw = d.runtime_minutes.filter(|&m| m > 0);
                let runtime_ticks_raw = d.runtime_ticks;
                let show_ends_at = !collection_mode && !series_mode && runtime_mins_raw.is_some();

                let play_item = d
                    .play_item_id
                    .as_deref()
                    .filter(|id| is_safe_media_id(id))
                    .map(str::to_string);

                let safe_trailers: Vec<TitleTrailer> = d
                    .trailers
                    .iter()
                    .filter(|t| {
                        t.local_item_id
                            .as_deref()
                            .is_some_and(is_safe_media_id)
                            || t.remote_url
                                .as_deref()
                                .and_then(safe_remote_trailer_url)
                                .is_some()
                    })
                    .cloned()
                    .collect();

                let is_admin = ctx
                    .session
                    .with_untracked(|s| s.as_ref().is_some_and(|x| x.user.is_admin));
                let jf_url = if is_admin {
                    d.jellyfin_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                        .map(str::to_string)
                } else {
                    None
                };

                let specs_rows = d
                    .media_specs
                    .as_ref()
                    .map(media_specs_rows)
                    .unwrap_or_default();
                let crew_groups = grouped_crew(&d.crew);
                let cast_list = d.cast.clone();
                let genres_list = d.genres.clone();
                let tagline = d
                    .tagline
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let overview = d
                    .overview
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);

                let title_for_tv = d.title.clone();
                let series_id_for_seasons = d.id.clone();
                let resolved_ep_id = d.resolved_episode_id.clone();
                let col_id_for_retry = d.id.clone();

                let local_trailer_count = safe_trailers
                    .iter()
                    .filter(|t| t.local_item_id.as_deref().is_some_and(is_safe_media_id))
                    .count();
                let remote_trailer_count = safe_trailers
                    .iter()
                    .filter(|t| {
                        !t.local_item_id.as_deref().is_some_and(is_safe_media_id)
                            && t.remote_url
                                .as_deref()
                                .and_then(safe_remote_trailer_url)
                                .is_some()
                    })
                    .count();
                // One way to watch the trailer: a trailer on the media server
                // replaces remote trailer links (native YouTube or external) for the same film.
                let safe_trailers: Vec<TitleTrailer> = if local_trailer_count > 0 {
                    safe_trailers
                        .into_iter()
                        .filter(|t| t.local_item_id.as_deref().is_some_and(is_safe_media_id))
                        .collect()
                } else {
                    safe_trailers
                };
                let mut local_trailer_idx = 0usize;
                let mut remote_trailer_idx = 0usize;

                view! {
                    <div class="mh-title-stack">
                        <article class="af-v2-panel mh-title-hero">
                            {move || match (&backdrop_src, backdrop_failed.get()) {
                                (Some(url), false) => view! {
                                    <div class="mh-title-backdrop">
                                        <img
                                            class="mh-title-backdrop-img"
                                            src=url.clone()
                                            alt=""
                                            on:error=move |_| backdrop_failed.set(true)
                                        />
                                    </div>
                                }
                                .into_any(),
                                _ => ().into_any(),
                            }}

                            <div class="mh-title-header">
                                <div class="mh-title-poster">
                                    {move || match (&poster_src, poster_failed.get()) {
                                        (Some(url), false) => view! {
                                            <img
                                                class="mh-poster-img"
                                                src=url.clone()
                                                alt=""
                                                on:error=move |_| poster_failed.set(true)
                                            />
                                        }
                                        .into_any(),
                                        _ => view! {
                                            <div class="mh-poster-fallback" aria-hidden="true">
                                                <Icon name=fallback_icon class="af-icon--lg" />
                                                <span>{fallback_label}</span>
                                            </div>
                                        }
                                        .into_any(),
                                    }}
                                </div>

                                <div class="mh-title-info">
                                    <div class="mh-title-eyebrow">{eyebrow}</div>
                                    <h1
                                        node_ref=heading_ref
                                        tabindex="-1"
                                        class="mh-title-heading"
                                    >
                                        {d.title.clone()}
                                    </h1>

                                    <div class="mh-title-meta-row">
                                        {year_label.map(|yr| view! {
                                            <span class="mh-title-meta-item">{yr}</span>
                                        })}
                                        // The certificate is a fact like the rest of the row: plain text
                                        // between dots, since a faint chip fill moved its label away from them.
                                        {official_rating.map(|r| view! {
                                            <span class="mh-title-meta-item mh-title-cert">{r}</span>
                                        })}
                                        {community_rating.map(|r| view! {
                                            <span
                                                class="mh-title-meta-item mh-title-rating"
                                                title=format!("Rated {r:.1} out of 10")
                                            >
                                                <Icon name=IconName::Star class="af-icon--sm" />
                                                <span class="af-sr-only">"Rated "</span>
                                                <span>{format!("{r:.1}")}</span>
                                            </span>
                                        })}
                                        {critic_rating.map(|c| view! {
                                            <span class="mh-title-meta-item" title="Critic score">
                                                {format!("{c:.0}% critics")}
                                            </span>
                                        })}
                                        {season_count_label.map(|sc| view! {
                                            <span class="mh-title-meta-item">{sc}</span>
                                        })}
                                        // Runtime and end time wrap as one unit, so "Ends at" never sits alone on a line.
                                        {(runtime_text.is_some() || show_ends_at).then(move || view! {
                                            <span class="mh-title-meta-group">
                                                {runtime_text.map(|rt| view! {
                                                    <span class="mh-title-meta-item">{rt}</span>
                                                })}
                                                {show_ends_at.then(|| {
                                                    view! {
                                                        <span class="mh-title-meta-item mh-title-ends-at">
                                                            <Icon name=IconName::Timer class="af-icon--sm" />
                                                            <span>
                                                                {move || {
                                                                    let _ = clock_tick.get();
                                                                    let resume_ticks = play_resume_ticks_sig.get();
                                                                    remaining_runtime_minutes(
                                                                        runtime_mins_raw,
                                                                        runtime_ticks_raw,
                                                                        resume_ticks,
                                                                    )
                                                                    .and_then(format_ends_at)
                                                                    .unwrap_or_default()
                                                                }}
                                                            </span>
                                                        </span>
                                                    }
                                                })}
                                            </span>
                                        })}
                                    </div>

                                    {(!genres_list.is_empty()).then(|| {
                                        view! {
                                            <ul class="mh-title-genres" aria-label="Genres">
                                                {genres_list
                                                    .into_iter()
                                                    .map(|g| view! { <li><Chip small=true>{g}</Chip></li> })
                                                    .collect_view()}
                                            </ul>
                                        }
                                    })}

                                    {tagline.map(|t| view! {
                                        <p class="mh-title-tagline">{t}</p>
                                    })}

                                    {overview.map(|ov| view! {
                                        <p class="mh-title-overview">{ov}</p>
                                    })}

                                    <div class="mh-title-actions">
                                        {move || {
                                            play_item_id_sig.get().map(|pid| {
                                                let pid_href = pid.clone();
                                                let pid_click = pid.clone();
                                                view! {
                                                    <a
                                                        class="af-v2-btn-primary mh-title-play-btn"
                                                        href=move || {
                                                            watch_href(&pid_href, play_resume_ticks_sig.get())
                                                        }
                                                        on:click=move |ev| {
                                                            if is_plain_primary_click(&ev) {
                                                                ev.prevent_default();
                                                                let target = watch_href(
                                                                    &pid_click,
                                                                    play_resume_ticks_sig.get_untracked(),
                                                                );
                                                                ctx.navigate(&target);
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::Play class="af-icon--sm" />
                                                        <span>{move || play_label_sig.get()}</span>
                                                    </a>
                                                }
                                            })
                                        }}

                                        {play_item.clone().map(|initial_pid| {
                                            let title_tv = title_for_tv.clone();
                                            let item_id_sig = Signal::derive(move || {
                                                play_item_id_sig
                                                    .get()
                                                    .unwrap_or_else(|| initial_pid.clone())
                                            });
                                            let ticks_sig = Signal::derive(move || {
                                                let t = play_resume_ticks_sig.get();
                                                (t > 0).then_some(t)
                                            });
                                            let title_sig = Signal::derive(move || Some(title_tv.clone()));
                                            view! {
                                                <crate::remote::PlayOnTvButton
                                                    item_id=item_id_sig
                                                    start_ticks=ticks_sig
                                                    item_title=title_sig
                                                    class="af-v2-btn mh-remote-trigger mh-title-action-btn"
                                                />
                                            }
                                        })}

                                        {safe_trailers
                                            .into_iter()
                                            .map(|trailer| {
                                                let raw_name = trailer.name.trim().to_string();
                                                if let Some(tid) = trailer
                                                    .local_item_id
                                                    .as_deref()
                                                    .filter(|id| is_safe_media_id(id))
                                                {
                                                    local_trailer_idx += 1;
                                                    let label = if local_trailer_count > 1 {
                                                        format!("Watch trailer {local_trailer_idx}")
                                                    } else {
                                                        "Watch trailer".to_string()
                                                    };
                                                    let title_attr = if raw_name.is_empty() {
                                                        label.clone()
                                                    } else {
                                                        raw_name
                                                    };
                                                    let href = format!("/watch/{tid}");
                                                    let nav_href = href.clone();
                                                    view! {
                                                        <a
                                                            class="af-v2-btn mh-title-action-btn"
                                                            href=href
                                                            title=title_attr
                                                            on:click=move |ev| {
                                                                if is_plain_primary_click(&ev) {
                                                                    ev.prevent_default();
                                                                    ctx.navigate(&nav_href);
                                                                }
                                                            }
                                                        >
                                                            <Icon name=IconName::Film class="af-icon--sm" />
                                                            <span>{label}</span>
                                                        </a>
                                                    }
                                                    .into_any()
                                                } else if let Some(remote_url) = trailer
                                                    .remote_url
                                                    .as_deref()
                                                    .and_then(safe_remote_trailer_url)
                                                {
                                                    remote_trailer_idx += 1;
                                                    let idx = remote_trailer_idx;
                                                    let url = remote_url.to_string();
                                                    // Every trailer button carries the film icon;
                                                    // YouTube links open in McHub's native player
                                                    // when available, and external fallbacks add a
                                                    // trailing arrow (and name YouTube explicitly).
                                                    view! {
                                                        {move || match resolve_remote_trailer_target(
                                                            &url,
                                                            tube_available.get(),
                                                        ) {
                                                            RemoteTrailerTarget::NativeTube { href } => {
                                                                let label = if remote_trailer_count > 1 {
                                                                    format!("Watch trailer {idx}")
                                                                } else {
                                                                    "Watch trailer".to_string()
                                                                };
                                                                let title_attr = if raw_name.is_empty() {
                                                                    label.clone()
                                                                } else {
                                                                    raw_name.clone()
                                                                };
                                                                let nav_href = href.clone();
                                                                view! {
                                                                    <a
                                                                        class="af-v2-btn mh-title-action-btn"
                                                                        href=href
                                                                        title=title_attr
                                                                        on:click=move |ev| {
                                                                            if is_plain_primary_click(&ev) {
                                                                                ev.prevent_default();
                                                                                ctx.navigate(&nav_href);
                                                                            }
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::Film class="af-icon--sm" />
                                                                        <span>{label}</span>
                                                                    </a>
                                                                }
                                                                .into_any()
                                                            }
                                                            RemoteTrailerTarget::External { href, is_youtube } => {
                                                                let base = if is_youtube {
                                                                    "YouTube trailer"
                                                                } else {
                                                                    "Watch trailer"
                                                                };
                                                                let label = if remote_trailer_count > 1 {
                                                                    format!("{base} {idx}")
                                                                } else {
                                                                    base.to_string()
                                                                };
                                                                let aria = format!("{label} (opens in a new tab)");
                                                                let title_attr = if raw_name.is_empty() {
                                                                    aria.clone()
                                                                } else {
                                                                    raw_name.clone()
                                                                };
                                                                view! {
                                                                    <a
                                                                        class="af-v2-btn mh-title-action-btn"
                                                                        href=href
                                                                        title=title_attr
                                                                        aria-label=aria
                                                                        target="_blank"
                                                                        rel="noopener noreferrer"
                                                                    >
                                                                        <Icon name=IconName::Film class="af-icon--sm" />
                                                                        <span>{label}</span>
                                                                        <Icon
                                                                            name=IconName::ExternalLink
                                                                            class="af-icon--sm mh-btn-external"
                                                                        />
                                                                    </a>
                                                                }
                                                                .into_any()
                                                            }
                                                        }}
                                                    }
                                                    .into_any()
                                                } else {
                                                    ().into_any()
                                                }
                                            })
                                            .collect_view()}

                                        // Library-state toggles trail the play / trailer actions as
                                        // compact icon buttons; the tint and aria-pressed carry state.
                                        <div class="mh-title-toggles">
                                            <button
                                                type="button"
                                                class="af-v2-btn mh-title-action-btn mh-title-toggle-btn"
                                                data-tone=move || is_favorite.get().then_some("bad")
                                                aria-pressed=move || is_favorite.get().to_string()
                                                aria-disabled=move || fav_busy.get().to_string()
                                                aria-label="Favorite"
                                                title=move || {
                                                    if is_favorite.get() {
                                                        "In your favorites — select to remove"
                                                    } else {
                                                        "Add to favorites"
                                                    }
                                                }
                                                on:click=toggle_favorite
                                            >
                                                {move || if is_favorite.get() {
                                                    view! {
                                                        <Icon
                                                            name=IconName::Heart
                                                            class="af-icon--sm af-icon--filled"
                                                        />
                                                    }
                                                    .into_any()
                                                } else {
                                                    view! {
                                                        <Icon name=IconName::Heart class="af-icon--sm" />
                                                    }
                                                    .into_any()
                                                }}
                                            </button>

                                            {(!collection_mode).then(|| {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn mh-title-action-btn mh-title-toggle-btn"
                                                        data-tone=move || is_played.get().then_some("ok")
                                                        aria-pressed=move || is_played.get().to_string()
                                                        aria-disabled=move || played_busy.get().to_string()
                                                        aria-label="Watched"
                                                        title=move || {
                                                            if is_played.get() {
                                                                "Watched — select to mark unwatched"
                                                            } else {
                                                                "Mark as watched"
                                                            }
                                                        }
                                                        on:click=toggle_played
                                                    >
                                                        // Same glyph either way; the ok tint marks watched.
                                                        <Icon name=IconName::Check class="af-icon--sm" />
                                                    </button>
                                                }
                                            })}
                                        </div>

                                        {jf_url.map(|url| view! {
                                            <a
                                                class="af-v2-btn mh-title-action-btn"
                                                data-variant="ghost"
                                                href=url
                                                target="_blank"
                                                rel="noopener noreferrer"
                                            >
                                                <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                                <span>"Open in Jellyfin"</span>
                                            </a>
                                        })}
                                    </div>
                                </div>
                            </div>
                        </article>

                        {series_mode.then(|| {
                            let series_id_tabs = series_id_for_seasons.clone();
                            let series_id_retry = series_id_for_seasons.clone();
                            let highlighted_ep = resolved_ep_id.clone();

                            view! {
                                <section class="af-v2-section mh-title-episodes" aria-label="Episodes">
                                    <div class="af-v2-section-head">
                                        <h2 class="af-v2-section-title">
                                            "Episodes"
                                            {move || {
                                                let count = episodes.with(Vec::len);
                                                (count > 0).then(|| view! {
                                                    <span class="af-v2-section-count">{count}</span>
                                                })
                                            }}
                                        </h2>
                                        <div class="af-v2-section-actions">
                                            {move || {
                                                let show_season_toggle = active_season_id.get().is_some()
                                                    && (episodes_loading.get() || active_season_has_playable.get());
                                                show_season_toggle.then(|| {
                                                    let all_watched = active_season_is_watched.get();
                                                    let is_busy = season_played_busy.get();
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="af-v2-btn af-v2-btn--sm mh-season-toggle-btn"
                                                            data-variant="ghost"
                                                            aria-disabled=is_busy.to_string()
                                                            on:click=toggle_season_played
                                                        >
                                                            <Icon name=IconName::Check class="af-icon--sm" />
                                                            <span>
                                                                {if all_watched {
                                                                    "Mark season unwatched"
                                                                } else {
                                                                    "Mark season watched"
                                                                }}
                                                            </span>
                                                        </button>
                                                    }
                                                })
                                            }}
                                        </div>
                                    </div>

                                    {move || {
                                        let list = seasons.get();
                                        let sid_base = series_id_tabs.clone();
                                        (!list.is_empty()).then(|| {
                                            view! {
                                                <div
                                                    class="mh-season-strip"
                                                    role="group"
                                                    aria-label="Seasons"
                                                >
                                                    {list
                                                        .into_iter()
                                                        .map(|s| {
                                                            let sid = s.id.clone();
                                                            let sid_active = sid.clone();
                                                            let sid_aria = sid.clone();
                                                            let sid_click = sid.clone();
                                                            let parent_id = sid_base.clone();
                                                            let sname = if s.name.trim().is_empty() {
                                                                if s.season_number == 0 {
                                                                    "Specials".to_string()
                                                                } else {
                                                                    format!("Season {}", s.season_number)
                                                                }
                                                            } else {
                                                                s.name.clone()
                                                            };
                                                            let unplayed = s.unplayed_count.filter(|&n| n > 0);
                                                            let s_played = s.played;

                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class=move || {
                                                                        if active_season_id.get().as_deref()
                                                                            == Some(sid_active.as_str())
                                                                        {
                                                                            "mh-season-chip mh-season-chip--active"
                                                                        } else {
                                                                            "mh-season-chip"
                                                                        }
                                                                    }
                                                                    aria-pressed=move || {
                                                                        (active_season_id.get().as_deref()
                                                                            == Some(sid_aria.as_str()))
                                                                        .to_string()
                                                                    }
                                                                    on:click=move |_| {
                                                                        if active_season_id
                                                                            .get_untracked()
                                                                            .as_deref()
                                                                            == Some(sid_click.as_str())
                                                                        {
                                                                            return;
                                                                        }
                                                                        let next_url = format!(
                                                                            "/library/title/{}?season={}",
                                                                            parent_id, sid_click
                                                                        );
                                                                        ctx.replace_path(&next_url);
                                                                        fetch_episodes(
                                                                            parent_id.clone(),
                                                                            Some(sid_click.clone()),
                                                                        );
                                                                    }
                                                                >
                                                                    <span>{sname}</span>
                                                                    {if let Some(n) = unplayed {
                                                                        let badge_title = if n == 1 {
                                                                            "1 unwatched episode".to_string()
                                                                        } else {
                                                                            format!("{n} unwatched episodes")
                                                                        };
                                                                        view! {
                                                                            <span
                                                                                class="mh-season-badge"
                                                                                title=badge_title
                                                                            >
                                                                                {format!("{n} left")}
                                                                            </span>
                                                                        }
                                                                        .into_any()
                                                                    } else if s_played {
                                                                        view! {
                                                                            <span
                                                                                class="mh-season-done"
                                                                                role="img"
                                                                                title="Watched"
                                                                                aria-label="Watched"
                                                                            >
                                                                                <Icon
                                                                                    name=IconName::Check
                                                                                    class="af-icon--sm"
                                                                                />
                                                                            </span>
                                                                        }
                                                                        .into_any()
                                                                    } else {
                                                                        ().into_any()
                                                                    }}
                                                                </button>
                                                            }
                                                        })
                                                        .collect_view()}
                                                </div>
                                            }
                                        })
                                    }}

                                    {move || {
                                        if let Some(err) = episodes_error.get() {
                                            let retry_series = series_id_retry.clone();
                                            return view! {
                                                <Callout
                                                    tone="warn"
                                                    title="Couldn't load episodes"
                                                    body=err
                                                >
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        on:click=move |_| {
                                                            fetch_episodes(
                                                                retry_series.clone(),
                                                                active_season_id.get_untracked(),
                                                            );
                                                        }
                                                    >
                                                        "Retry"
                                                    </button>
                                                </Callout>
                                            }
                                            .into_any();
                                        }

                                        if episodes_loading.get() {
                                            return view! {
                                                <div class="mh-episode-list" aria-hidden="true">
                                                    {(0..4)
                                                        .map(|_| view! {
                                                            <div class="mh-episode-row mh-skeleton-shell">
                                                                <div class="af-v2-skeleton mh-episode-thumb-skeleton"></div>
                                                                <div class="mh-episode-body">
                                                                    <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--title"></span>
                                                                    <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--meta"></span>
                                                                </div>
                                                            </div>
                                                        })
                                                        .collect_view()}
                                                </div>
                                            }
                                            .into_any();
                                        }

                                        let ep_list = episodes.get();
                                        if ep_list.is_empty() {
                                            return view! {
                                                <div class="af-v2-panel">
                                                    <EmptyState
                                                        icon=IconName::Tv
                                                        title="No episodes in this season"
                                                        hint="Try choosing another season above."
                                                    />
                                                </div>
                                            }
                                            .into_any();
                                        }

                                        let hl = highlighted_ep.clone();
                                        view! {
                                            <div class="mh-episode-list">
                                                {ep_list
                                                    .into_iter()
                                                    .map(|ep| {
                                                        let ep_id = ep.id.clone();
                                                        let is_hl = hl.as_deref() == Some(ep_id.as_str());
                                                        let busy_sig = Signal::derive(move || {
                                                            episode_busy_ids.with(|set| set.contains(&ep_id))
                                                        });
                                                        view! {
                                                            <EpisodeRow
                                                                episode=ep
                                                                highlighted=is_hl
                                                                busy=busy_sig
                                                                on_toggle_played=toggle_episode_played
                                                            />
                                                        }
                                                    })
                                                    .collect_view()}
                                            </div>
                                        }
                                        .into_any()
                                    }}
                                </section>
                            }
                        })}

                        {collection_mode.then(|| {
                            view! {
                                <section class="af-v2-section" aria-label="Collection contents">
                                    <div class="af-v2-section-head">
                                        <h2 class="af-v2-section-title">
                                            "In this collection"
                                            {move || {
                                                let cnt = children_items.with(Vec::len);
                                                (cnt > 0).then(|| view! {
                                                    <span class="af-v2-section-count">{cnt}</span>
                                                })
                                            }}
                                        </h2>
                                    </div>
                                    {move || {
                                        if let Some(err) = children_error.get() {
                                            let retry_id = col_id_for_retry.clone();
                                            return view! {
                                                <Callout
                                                    tone="warn"
                                                    title="Couldn't load collection items"
                                                    body=err
                                                >
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        on:click=move |_| fetch_children(retry_id.clone())
                                                    >
                                                        "Retry"
                                                    </button>
                                                </Callout>
                                            }
                                            .into_any();
                                        }
                                        if children_loading.get() {
                                            return view! { <LibraryGridSkeleton count=6 /> }.into_any();
                                        }
                                        let list = children_items.get();
                                        if list.is_empty() {
                                            return view! {
                                                <div class="af-v2-panel">
                                                    <EmptyState
                                                        icon=IconName::LayoutGrid
                                                        title="This collection is empty"
                                                        hint="Titles added to this collection in your library will appear here."
                                                    />
                                                </div>
                                            }
                                            .into_any();
                                        }
                                        view! {
                                            <div class="mh-lib-grid">
                                                {list
                                                    .into_iter()
                                                    .map(|item| view! { <LibraryPosterCard item=item /> })
                                                    .collect_view()}
                                            </div>
                                        }
                                        .into_any()
                                    }}
                                </section>
                            }
                        })}

                        {(!cast_list.is_empty() || !crew_groups.is_empty()).then(|| {
                            view! {
                                <section class="af-v2-section" aria-label="Cast and crew">
                                    <div class="af-v2-section-head">
                                        <h2 class="af-v2-section-title">"Cast & crew"</h2>
                                    </div>
                                    {(!cast_list.is_empty()).then(|| {
                                        view! {
                                            <div class="mh-cast-strip">
                                                {cast_list
                                                    .into_iter()
                                                    .map(|person| view! { <CastCard person=person /> })
                                                    .collect_view()}
                                            </div>
                                        }
                                    })}
                                    {(!crew_groups.is_empty()).then(|| {
                                        view! {
                                            <dl class="af-v2-facts mh-crew-facts">
                                                {crew_groups
                                                    .into_iter()
                                                    .map(|(role, names)| {
                                                        let val = names.join(", ");
                                                        let val_title = val.clone();
                                                        view! {
                                                            <div class="af-v2-fact">
                                                                <dt class="af-v2-fact-label">{role}</dt>
                                                                <dd class="af-v2-fact-value" title=val_title>
                                                                    {val}
                                                                </dd>
                                                            </div>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </dl>
                                        }
                                    })}
                                </section>
                            }
                        })}

                        {(!specs_rows.is_empty()).then(|| {
                            view! {
                                <section class="af-v2-section" aria-label="Video and audio details">
                                    <div class="af-v2-section-head">
                                        <h2 class="af-v2-section-title">"Video & audio details"</h2>
                                    </div>
                                    <dl class="af-v2-facts mh-media-specs">
                                        {specs_rows
                                            .into_iter()
                                            .map(|(label, val)| {
                                                let val_title = val.clone();
                                                view! {
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">{label}</dt>
                                                        <dd class="af-v2-fact-value" title=val_title>
                                                            {val}
                                                        </dd>
                                                    </div>
                                                }
                                            })
                                            .collect_view()}
                                    </dl>
                                </section>
                            }
                        })}

                        {move || {
                            let list = similar_items.get();
                            let is_loading = similar_loading.get();
                            if !is_loading && list.is_empty() {
                                return ().into_any();
                            }
                            view! {
                                <section class="af-v2-section" aria-label="More like this">
                                    <div class="af-v2-section-head">
                                        <h2 class="af-v2-section-title">
                                            "More like this"
                                            {(!list.is_empty()).then(|| view! {
                                                <span class="af-v2-section-count">{list.len()}</span>
                                            })}
                                        </h2>
                                    </div>
                                    {if is_loading && list.is_empty() {
                                        view! { <LibraryGridSkeleton count=6 /> }.into_any()
                                    } else {
                                        view! {
                                            <div class="mh-shelf-rail mh-shelf-rail--posters">
                                                {list
                                                    .into_iter()
                                                    .map(|item| view! { <LibraryPosterCard item=item /> })
                                                    .collect_view()}
                                            </div>
                                        }
                                        .into_any()
                                    }}
                                </section>
                            }
                            .into_any()
                        }}
                    </div>
                }
                .into_any()
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_specials_season_last() {
        let input = vec![
            SeasonEntry {
                id: "s0".into(),
                name: "Specials".into(),
                season_number: 0,
                ..Default::default()
            },
            SeasonEntry {
                id: "s2".into(),
                name: "Season 2".into(),
                season_number: 2,
                ..Default::default()
            },
            SeasonEntry {
                id: "s1".into(),
                name: "Season 1".into(),
                season_number: 1,
                ..Default::default()
            },
        ];
        let sorted = sort_seasons(input);
        let ids: Vec<&str> = sorted.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["s1", "s2", "s0"]);
    }

    #[test]
    fn remote_trailer_url_requires_https() {
        assert_eq!(
            safe_remote_trailer_url("https://www.youtube.com/watch?v=abc"),
            Some("https://www.youtube.com/watch?v=abc")
        );
        assert_eq!(safe_remote_trailer_url("http://example.com/t"), None);
        assert_eq!(safe_remote_trailer_url("javascript:alert(1)"), None);
    }

    #[test]
    fn media_specs_rows_formats_all_fields() {
        let specs = TitleMediaSpecs {
            resolution: Some("4K".into()),
            hdr: Some("Dolby Vision".into()),
            video_codec: Some("HEVC".into()),
            audio_codec: Some("TrueHD".into()),
            audio_channels: Some("7.1".into()),
            subtitle_languages: vec!["English".into(), "Spanish".into()],
            container: Some("mkv".into()),
            version_count: 2,
        };
        let rows = media_specs_rows(&specs);
        assert_eq!(
            rows,
            vec![
                ("Resolution", "4K".into()),
                ("HDR", "Dolby Vision".into()),
                ("Video", "HEVC".into()),
                ("Audio", "TrueHD · 7.1".into()),
                ("Subtitles", "English, Spanish".into()),
                ("Format", "MKV".into()),
                ("Versions", "2 versions".into()),
            ]
        );
    }
}
