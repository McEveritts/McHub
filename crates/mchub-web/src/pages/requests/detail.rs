//! Movie & TV title detail view (`/requests/movie/{id}`, `/requests/tv/{id}`).

use leptos::prelude::*;
use mchub_models::{
    is_safe_media_id, requests_paths, MediaRef, RequestAvailability, RequestBootstrapResponse,
    RequestCastMember, RequestMediaKind, RequestTitleDetail,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{format_runtime, get_json_cancellable, initials, RequestCanceler};
use crate::components::{
    resolve_remote_trailer_target, Callout, Chip, EmptyState, RemoteTrailerTarget,
};
use crate::icons::{Icon, IconName};

use super::cards::{availability_4k_full_label, media_kind_icon, DetailSkeleton};
use super::queue::RequestRow;
use super::{
    can_request_tier, is_plain_primary_click, is_safe_external_http_url, is_seerr_reconnect_err,
    to_mchub_media_kind, RequestModalTarget,
};

/// Same cast tile as the Library title page: photo (or initials) over name/role.
#[component]
fn CastCard(member: RequestCastMember) -> impl IntoView {
    let img_failed = RwSignal::new(false);
    let profile_url = member.profile_url.filter(|u| !u.trim().is_empty());
    let name = member.name.clone();
    let name_attr = name.clone();
    let alt_name = name.clone();
    let fallback_initials = initials(&name);
    let character = member.character.filter(|c| !c.trim().is_empty());

    view! {
        <article class="mh-cast-card">
            <div class="mh-cast-photo">
                {move || match (&profile_url, img_failed.get()) {
                    (Some(url), false) => view! {
                        <img
                            class="mh-cast-img"
                            src=url.clone()
                            alt=alt_name.clone()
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
                <div class="mh-cast-name" title=name_attr>{name}</div>
                {character.map(|role| {
                    let role_attr = role.clone();
                    view! { <div class="mh-cast-role" title=role_attr>{role}</div> }
                })}
            </div>
        </article>
    }
}

#[component]
pub fn TitleDetailView(
    media_type: Signal<RequestMediaKind>,
    tmdb_id: Signal<u64>,
    bootstrap: Signal<Option<RequestBootstrapResponse>>,
    refresh_nonce: RwSignal<u64>,
    on_open_request: Callback<RequestModalTarget>,
    on_mutated: Callback<()>,
    on_reconnect_needed: Callback<()>,
) -> impl IntoView {
    let ctx = crate::app();
    let tube_available = Memo::new(move |_| {
        ctx.session
            .with(|s| s.as_ref().is_some_and(|x| x.tube.enabled && x.tube.allowed))
    });
    let detail = RwSignal::new(None::<RequestTitleDetail>);
    let loading = RwSignal::new(true);
    let error = RwSignal::new(None::<(u16, String)>);
    let backdrop_failed = RwSignal::new(false);
    let poster_failed = RwSignal::new(false);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = canceler.try_with_value(RequestCanceler::abort);
    });

    let load_detail = move |kind: RequestMediaKind, id: u64, reset_existing: bool| {
        if reset_existing {
            let _ = detail.try_set(None);
            let _ = loading.try_set(true);
            let _ = backdrop_failed.try_set(false);
            let _ = poster_failed.try_set(false);
        } else if detail.try_with_untracked(Option::is_none).unwrap_or(true) {
            let _ = loading.try_set(true);
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        let url = requests_paths::title_detail(kind, id);
        spawn_local(async move {
            let Some(res) = get_json_cancellable::<RequestTitleDetail>(&url, &c).await else {
                return;
            };
            let _ = loading.try_set(false);
            match res {
                Ok(d) => {
                    let _ = detail.try_set(Some(d));
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        let _ = on_reconnect_needed.try_run(());
                    } else {
                        let _ = error.try_set(Some((err.status, err.message)));
                    }
                }
            }
        });
    };

    let last_target = RwSignal::new(None::<(RequestMediaKind, u64)>);
    Effect::new(move |_| {
        let kind = media_type.get();
        let id = tmdb_id.get();
        let _nonce = refresh_nonce.get();
        if id == 0 {
            return;
        }
        let target_changed = last_target.get_untracked() != Some((kind, id));
        last_target.set(Some((kind, id)));
        load_detail(kind, id, target_changed);
    });

    view! {
        <div class="mh-req-detail">
            <div class="mh-req-back-row">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-title-back-btn"
                    data-variant="ghost"
                    on:click=move |_| ctx.navigate("/requests")
                >
                    <Icon name=IconName::ArrowLeft class="af-icon--sm" />
                    <span>"Back to Discover"</span>
                </button>
            </div>

            {move || {
                if loading.get() && detail.with(Option::is_none) {
                    return view! { <DetailSkeleton /> }.into_any();
                }

                if let Some((status_code, err_msg)) = error.get() {
                    if detail.with(Option::is_none) {
                        if status_code == 404 {
                            return view! {
                                <EmptyState
                                    icon=IconName::Search
                                    title="Title not found"
                                    hint="This movie or TV show couldn't be found."
                                >
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        on:click=move |_| ctx.navigate("/requests")
                                    >
                                        "Back to Discover"
                                    </button>
                                </EmptyState>
                            }
                            .into_any();
                        }
                        return view! {
                            <div class="mh-req-state">
                                <Callout
                                    tone="warn"
                                    title="Couldn't load title details"
                                    body=err_msg
                                >
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        on:click=move |_| {
                                            load_detail(
                                                media_type.get_untracked(),
                                                tmdb_id.get_untracked(),
                                                false,
                                            )
                                        }
                                    >
                                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                        <span>"Try again"</span>
                                    </button>
                                </Callout>
                            </div>
                        }
                        .into_any();
                    }
                }

                let Some(d) = detail.get() else {
                    return ().into_any();
                };

                let boot = bootstrap.get();
                let caps = boot
                    .as_ref()
                    .map(|b| b.capabilities.clone())
                    .unwrap_or_default();
                let features = boot
                    .as_ref()
                    .map(|b| b.features.clone())
                    .unwrap_or_default();

                let backdrop_url = d.backdrop_url.clone().filter(|u| !u.trim().is_empty());
                let poster_url = d.poster_url.clone().filter(|u| !u.trim().is_empty());
                let kind_icon = media_kind_icon(d.media_type);
                let kind_label = d.media_type.label();
                let title_text = d.title.clone();
                let tagline = d.tagline.clone().filter(|t| !t.trim().is_empty());
                let overview = (!d.overview.trim().is_empty()).then(|| d.overview.clone());

                // Same meta row as the library title page: separate items,
                // the content rating as a small chip, then the star score.
                let meta_year = d.year.map(|year| year.to_string());
                let meta_content_rating = d
                    .content_rating
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let meta_seasons =
                    d.number_of_seasons
                        .filter(|&n| n > 0)
                        .map(|seasons| {
                            if seasons == 1 {
                                "1 season".to_string()
                            } else {
                                format!("{seasons} seasons")
                            }
                        });
                let meta_runtime = d
                    .runtime_mins
                    .map(format_runtime)
                    .filter(|rt| !rt.is_empty());
                // "Released" is the expected state for a requestable title, so only the
                // informative production states ("In Production", "Planned", …) are shown.
                let meta_status = d
                    .status_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("released"))
                    .map(str::to_string);
                let score = d.vote_average.filter(|&v| v > 0.0);

                let avail = d.availability;
                let avail_4k = d.availability_4k;
                let show_std_chip =
                    avail != RequestAvailability::Unknown && !avail.label().is_empty();
                let show_4k_chip = avail_4k != RequestAvailability::Unknown
                    && !availability_4k_full_label(avail_4k).is_empty();

                let watch_item_id = d
                    .watch_item_id
                    .clone()
                    .filter(|id| is_safe_media_id(id));
                let has_watch = watch_item_id.is_some();
                let is_blocklisted = avail == RequestAvailability::Blocklisted;
                let can_req_std = can_request_tier(&d, &features, &caps, false);
                let can_req_4k = can_request_tier(&d, &features, &caps, true);
                let can_report = matches!(
                    avail,
                    RequestAvailability::Available | RequestAvailability::PartiallyAvailable
                );
                let trailer_url = d
                    .trailer_url
                    .clone()
                    .filter(|u| is_safe_external_http_url(u));

                let detail_for_std = d.clone();
                let detail_for_4k = d.clone();

                let chat_watch_id = watch_item_id.clone();
                let chat_title = d.title.clone();
                let chat_kind = to_mchub_media_kind(d.media_type);
                let chat_year = d.year;
                let chat_tmdb_id = d.tmdb_id;

                let issue_watch_id = watch_item_id.clone();
                let issue_title = d.title.clone();
                let issue_kind = to_mchub_media_kind(d.media_type);
                let issue_detail = d.year.map(|y| y.to_string());

                let visible_seasons: Vec<_> = if d.media_type == RequestMediaKind::Tv {
                    d.seasons
                        .iter()
                        .filter(|s| {
                            s.season_number > 0
                                || features.enable_special_episodes
                                || s.requested
                                || s.requested_4k
                                || s.availability != RequestAvailability::Unknown
                                || s.availability_4k != RequestAvailability::Unknown
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };

                let cast_members: Vec<RequestCastMember> =
                    d.cast.iter().take(12).cloned().collect();
                let existing_requests = d.requests.clone();
                let seasons_count = visible_seasons.len();
                let requests_count = existing_requests.len();
                let genres = d.genres.clone();

                view! {
                    {error.get().map(|(_, msg)| view! {
                        <Callout tone="warn" title="Couldn't refresh title" body=msg />
                    })}

                    <div class="mh-req-hero">
                        {move || match (&backdrop_url, backdrop_failed.get()) {
                            (Some(url), false) => view! {
                                <div class="mh-req-backdrop-frame">
                                    <img
                                        class="mh-req-backdrop-img"
                                        src=url.clone()
                                        alt=""
                                        loading="lazy"
                                        on:error=move |_| backdrop_failed.set(true)
                                    />
                                </div>
                            }
                            .into_any(),
                            _ => ().into_any(),
                        }}

                        <div class="mh-req-hero-panel">
                            <div class="mh-req-detail-poster">
                                {move || match (&poster_url, poster_failed.get()) {
                                    (Some(url), false) => view! {
                                        <img
                                            class="mh-req-poster-img"
                                            src=url.clone()
                                            alt=title_text.clone()
                                            loading="lazy"
                                            on:error=move |_| poster_failed.set(true)
                                        />
                                    }
                                    .into_any(),
                                    _ => view! {
                                        <div class="mh-req-poster-fallback">
                                            <Icon name=kind_icon class="af-icon--lg" />
                                            <span>{kind_label}</span>
                                        </div>
                                    }
                                    .into_any(),
                                }}
                            </div>

                            <div class="mh-req-detail-info">
                                <div class="mh-title-eyebrow">{kind_label}</div>
                                <h1 class="mh-req-detail-title">{d.title.clone()}</h1>

                                <div class="mh-req-detail-meta">
                                    {meta_year.map(|yr| view! {
                                        <span class="mh-title-meta-item">{yr}</span>
                                    })}
                                    {meta_content_rating.map(|r| view! {
                                        <span class="mh-title-meta-item mh-title-cert">{r}</span>
                                    })}
                                    {score.map(|r| view! {
                                        <span
                                            class="mh-title-meta-item mh-title-rating"
                                            title=format!("Rated {r:.1} out of 10 on TMDB")
                                        >
                                            <Icon name=IconName::Star class="af-icon--sm" />
                                            <span class="af-sr-only">"TMDB rating "</span>
                                            <span>{format!("{r:.1}")}</span>
                                        </span>
                                    })}
                                    {meta_seasons.map(|sc| view! {
                                        <span class="mh-title-meta-item">{sc}</span>
                                    })}
                                    {meta_runtime.map(|rt| view! {
                                        <span class="mh-title-meta-item">{rt}</span>
                                    })}
                                    {meta_status.map(|st| view! {
                                        <span class="mh-title-meta-item">{st}</span>
                                    })}
                                    // Availability closes the facts row instead of taking a row of its own.
                                    {(show_std_chip || show_4k_chip).then(|| view! {
                                        <span class="mh-req-detail-badges">
                                            {show_std_chip.then(|| view! {
                                                <Chip small=true tone=avail.tone()>{avail.label()}</Chip>
                                            })}
                                            {show_4k_chip.then(|| view! {
                                                <Chip small=true tone=avail_4k.tone()>
                                                    {availability_4k_full_label(avail_4k)}
                                                </Chip>
                                            })}
                                        </span>
                                    })}
                                </div>

                                {(!genres.is_empty()).then(|| view! {
                                    <div class="mh-req-genres">
                                        {genres
                                            .into_iter()
                                            .map(|g| view! { <Chip small=true>{g}</Chip> })
                                            .collect_view()}
                                    </div>
                                })}

                                {tagline.map(|t| view! {
                                    <p class="mh-req-detail-tagline">{t}</p>
                                })}

                                {overview.map(|ov| view! {
                                    <p class="mh-req-detail-overview">{ov}</p>
                                })}

                                <div class="mh-req-detail-actions">
                                    {watch_item_id.clone().map(|id| view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn-primary mh-title-play-btn"
                                            on:click=move |_| ctx.open_watch(&id)
                                        >
                                            <Icon name=IconName::Play class="af-icon--sm" />
                                            <span>"Watch now"</span>
                                        </button>
                                    })}

                                    {is_blocklisted.then(|| view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn mh-title-action-btn"
                                            disabled=true
                                        >
                                            <Icon name=IconName::Ban class="af-icon--sm" />
                                            <span>"Unavailable"</span>
                                        </button>
                                    })}

                                    {can_req_std.then(|| {
                                        let cls = if !has_watch {
                                            "af-v2-btn-primary mh-title-play-btn"
                                        } else {
                                            "af-v2-btn mh-title-action-btn"
                                        };
                                        let target_detail = detail_for_std.clone();
                                        view! {
                                            <button
                                                type="button"
                                                class=cls
                                                on:click=move |_| {
                                                    on_open_request.run(RequestModalTarget {
                                                        detail: target_detail.clone(),
                                                        initial_4k: false,
                                                    });
                                                }
                                            >
                                                <Icon name=IconName::Plus class="af-icon--sm" />
                                                <span>"Request"</span>
                                            </button>
                                        }
                                    })}

                                    {can_req_4k.then(|| {
                                        let cls = if !has_watch && !can_req_std {
                                            "af-v2-btn-primary mh-title-play-btn"
                                        } else {
                                            "af-v2-btn mh-title-action-btn"
                                        };
                                        let target_detail = detail_for_4k.clone();
                                        view! {
                                            <button
                                                type="button"
                                                class=cls
                                                on:click=move |_| {
                                                    on_open_request.run(RequestModalTarget {
                                                        detail: target_detail.clone(),
                                                        initial_4k: true,
                                                    });
                                                }
                                            >
                                                <Icon name=IconName::Sparkles class="af-icon--sm" />
                                                <span>"Request 4K"</span>
                                            </button>
                                        }
                                    })}

                                    // Open YouTube trailers in McHub's native YouTube player when
                                    // available; otherwise keep the external new-tab link.
                                    {trailer_url.map(|url| {
                                        move || match resolve_remote_trailer_target(
                                            &url,
                                            tube_available.get(),
                                        ) {
                                            RemoteTrailerTarget::NativeTube { href } => {
                                                let nav_href = href.clone();
                                                view! {
                                                    <a
                                                        class="af-v2-btn mh-title-action-btn"
                                                        href=href
                                                        title="Watch trailer"
                                                        on:click=move |ev| {
                                                            if is_plain_primary_click(&ev) {
                                                                ev.prevent_default();
                                                                ctx.navigate(&nav_href);
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::Film class="af-icon--sm" />
                                                        <span>"Watch trailer"</span>
                                                    </a>
                                                }
                                                .into_any()
                                            }
                                            RemoteTrailerTarget::External { href, is_youtube } => {
                                                let label = if is_youtube {
                                                    "YouTube trailer"
                                                } else {
                                                    "Watch trailer"
                                                };
                                                let aria = format!("{label} (opens in a new tab)");
                                                view! {
                                                    <a
                                                        class="af-v2-btn mh-title-action-btn"
                                                        href=href
                                                        title=aria.clone()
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
                                        }
                                    })}

                                    // As on a library title, the quieter actions trail as square
                                    // icon buttons, so the row stays one primary and filled
                                    // secondaries with no third button weight.
                                    <div class="mh-title-toggles">
                                        <button
                                            type="button"
                                            class="af-v2-btn mh-title-action-btn mh-title-toggle-btn"
                                            aria-label="Chat about this"
                                            title="Chat about this"
                                            on:click=move |_| {
                                                ctx.open_discuss_with_media_ref(MediaRef {
                                                    item_id: chat_watch_id.clone(),
                                                    title: chat_title.clone(),
                                                    kind: chat_kind,
                                                    subtitle: None,
                                                    year: chat_year,
                                                    tmdb_id: Some(chat_tmdb_id),
                                                });
                                            }
                                        >
                                            <Icon name=IconName::MessageSquare class="af-icon--sm" />
                                        </button>

                                        {can_report.then(|| {
                                            let r_id = issue_watch_id.clone();
                                            let r_title = issue_title.clone();
                                            let r_detail = issue_detail.clone();
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn mh-title-action-btn mh-title-toggle-btn"
                                                    aria-label="Report a problem"
                                                    title="Report a problem"
                                                    on:click=move |_| {
                                                        ctx.open_issue_for_title(
                                                            issue_kind,
                                                            r_id.clone(),
                                                            r_title.clone(),
                                                            r_detail.clone(),
                                                        );
                                                    }
                                                >
                                                    <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                                                </button>
                                            }
                                        })}
                                    </div>
                                </div>
                            </div>
                        </div>
                    </div>

                    {(!visible_seasons.is_empty()).then(|| view! {
                        <section class="mh-req-section mh-req-seasons">
                            <div class="mh-req-shelf-head">
                                <h3 class="mh-req-shelf-title">
                                    "Seasons"
                                    <span class="af-v2-section-count">{seasons_count}</span>
                                </h3>
                            </div>
                            <div class="mh-req-season-list">
                                {visible_seasons
                                    .into_iter()
                                    .map(|season| {
                                        let eps_text = if season.episode_count == 1 {
                                            "1 episode".to_string()
                                        } else {
                                            format!("{} episodes", season.episode_count)
                                        };
                                        let meta = match season
                                            .air_date
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            Some(date) => format!("{eps_text} · {date}"),
                                            None => eps_text,
                                        };
                                        let std_status = if season.availability != RequestAvailability::Unknown {
                                            Some((season.availability.tone(), season.availability.label()))
                                        } else if season.requested {
                                            Some(("warn", "Requested"))
                                        } else {
                                            None
                                        };
                                        let fourk_status = if season.availability_4k != RequestAvailability::Unknown {
                                            Some((
                                                season.availability_4k.tone(),
                                                availability_4k_full_label(season.availability_4k),
                                            ))
                                        } else if season.requested_4k {
                                            Some(("warn", "4K · Requested"))
                                        } else {
                                            None
                                        };
                                        let has_status = std_status.is_some() || fourk_status.is_some();
                                        view! {
                                            <div class="mh-req-season-row">
                                                <div class="mh-req-season-main">
                                                    <strong>{season.name}</strong>
                                                    <span>{meta}</span>
                                                </div>
                                                <div class="mh-req-season-badges">
                                                    {std_status.map(|(tone, label)| view! {
                                                        <Chip tone=tone small=true>{label}</Chip>
                                                    })}
                                                    {fourk_status.map(|(tone, label)| view! {
                                                        <Chip tone=tone small=true>{label}</Chip>
                                                    })}
                                                    {(!has_status).then(|| view! {
                                                        <Chip small=true>"Not requested"</Chip>
                                                    })}
                                                </div>
                                            </div>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        </section>
                    })}

                    {(!existing_requests.is_empty()).then(|| view! {
                        <section class="mh-req-section">
                            <div class="mh-req-shelf-head">
                                <h3 class="mh-req-shelf-title">
                                    "Requests for this title"
                                    <span class="af-v2-section-count">{requests_count}</span>
                                </h3>
                            </div>
                            <div class="mh-req-list">
                                {existing_requests
                                    .into_iter()
                                    .map(|req| view! {
                                        <RequestRow
                                            req=req
                                            compact=true
                                            show_requester=true
                                            on_mutated=on_mutated
                                            on_reconnect_needed=on_reconnect_needed
                                        />
                                    })
                                    .collect_view()}
                            </div>
                        </section>
                    })}

                    {(!cast_members.is_empty()).then(|| view! {
                        <section class="mh-req-section">
                            <div class="mh-req-shelf-head">
                                <h3 class="mh-req-shelf-title">"Cast"</h3>
                            </div>
                            <div class="mh-cast-strip">
                                {cast_members
                                    .into_iter()
                                    .map(|member| view! { <CastCard member=member /> })
                                    .collect_view()}
                            </div>
                        </section>
                    })}
                }
                .into_any()
            }}
        </div>
    }
}
