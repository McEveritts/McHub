//! Shared 2:3 poster cards and skeleton grids for Library Browse, Collections,
//! and Title Detail "More like this" shelves.

use leptos::prelude::*;
use mchub_models::{is_safe_media_id, LibraryItem, MediaKind};

use super::{
    is_plain_primary_click, library_item_meta, partial_progress_pct, remember_title_origin,
    title_href,
};
use crate::icons::{Icon, IconName};

fn item_fallback_icon(item: &LibraryItem) -> (IconName, &'static str) {
    if item.is_collection || item.item_type.eq_ignore_ascii_case("boxset") {
        (IconName::LayoutGrid, "Collection")
    } else {
        match item.kind {
            MediaKind::Movie => (IconName::Film, "Movie"),
            MediaKind::Series | MediaKind::Episode => (IconName::Tv, "TV Show"),
            MediaKind::LiveTv => (IconName::Radio, "Live TV"),
            MediaKind::General => (IconName::Library, "Library"),
        }
    }
}

#[component]
pub fn LibraryPosterCard(item: LibraryItem, #[prop(optional)] compact: bool) -> impl IntoView {
    let ctx = crate::app();
    let img_failed = RwSignal::new(false);

    let id = item.id.clone();
    let safe_id = is_safe_media_id(&id);
    let href = if safe_id {
        title_href(&id)
    } else {
        "/library".to_string()
    };

    let title = item.title.clone();
    let title_attr = title.clone();
    let meta = library_item_meta(&item);
    let is_collection = item.is_collection || item.item_type.eq_ignore_ascii_case("boxset");

    let src = item
        .image_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    let (fallback_icon, fallback_label) = item_fallback_icon(&item);

    let is_favorite = item.is_favorite;
    let is_played = item.played;
    let unplayed_count = item.unplayed_count.filter(|&n| n > 0);
    let child_count = if is_collection {
        item.child_count.filter(|&n| n > 0)
    } else {
        None
    };
    let rating = if is_collection {
        None
    } else {
        item.community_rating.filter(|&r| r.is_finite() && r > 0.0)
    };
    let progress = partial_progress_pct(
        item.played,
        item.played_percentage,
        item.resume_position_ticks,
        item.runtime_ticks,
    );

    let card_cls = if compact {
        "mh-lib-card mh-lib-card--compact"
    } else {
        "mh-lib-card"
    };

    let nav_href = href.clone();

    view! {
        <article class=card_cls>
            <a
                class="mh-lib-card-link"
                href=href
                on:click=move |ev| {
                    if is_plain_primary_click(&ev) {
                        ev.prevent_default();
                        if safe_id {
                            remember_title_origin(&ctx.path.get_untracked());
                            ctx.navigate(&nav_href);
                        }
                    }
                }
            >
                <div class="mh-lib-poster">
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
                                <Icon name=fallback_icon class="af-icon--lg" />
                                <span>{fallback_label}</span>
                            </div>
                        }
                        .into_any(),
                    }}

                    {(is_favorite || is_played).then(|| {
                        view! {
                            <div class="mh-lib-poster-badges-left">
                                {is_favorite.then(|| view! {
                                    <span
                                        class="mh-lib-badge mh-lib-badge--fav"
                                        role="img"
                                        title="Favorite"
                                        aria-label="Favorite"
                                    >
                                        <Icon name=IconName::Heart class="af-icon--sm af-icon--filled" />
                                    </span>
                                })}
                                {is_played.then(|| view! {
                                    <span
                                        class="mh-lib-badge mh-lib-badge--watched"
                                        role="img"
                                        title="Watched"
                                        aria-label="Watched"
                                    >
                                        <Icon name=IconName::Check class="af-icon--sm" />
                                    </span>
                                })}
                            </div>
                        }
                    })}

                    {if let Some(n) = unplayed_count {
                        let badge_title = if n == 1 {
                            "1 unwatched episode".to_string()
                        } else {
                            format!("{n} unwatched episodes")
                        };
                        view! {
                            <span
                                class="mh-lib-badge mh-lib-badge--count mh-lib-poster-badge-tr"
                                role="img"
                                title=badge_title.clone()
                                aria-label=badge_title
                            >
                                {n}
                            </span>
                        }
                        .into_any()
                    } else if let Some(n) = child_count {
                        let badge_title = if n == 1 {
                            "1 title in collection".to_string()
                        } else {
                            format!("{n} titles in collection")
                        };
                        view! {
                            <span
                                class="mh-lib-badge mh-lib-poster-badge-tr"
                                role="img"
                                title=badge_title.clone()
                                aria-label=badge_title
                            >
                                {n}
                            </span>
                        }
                        .into_any()
                    } else {
                        ().into_any()
                    }}

                    {rating.map(|r| {
                        view! {
                            <span class="mh-lib-rating-tag" title=format!("Rated {r:.1} out of 10")>
                                <Icon name=IconName::Star class="af-icon--sm" />
                                <span class="af-sr-only">"Rated "</span>
                                <span>{format!("{r:.1}")}</span>
                            </span>
                        }
                    })}

                    {progress.map(|p| {
                        view! {
                            <span
                                class="mh-poster-progress"
                                role="progressbar"
                                aria-label="Watch progress"
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow=format!("{p:.0}")
                            >
                                <span
                                    class="mh-poster-progress-fill"
                                    style:width=format!("{p:.1}%")
                                ></span>
                            </span>
                        }
                    })}
                </div>

                <div class="mh-lib-card-body">
                    <h3 class="mh-lib-card-title" title=title_attr>{title}</h3>
                    <p class="mh-lib-card-meta">{meta}</p>
                </div>
            </a>
        </article>
    }
}

#[component]
pub fn LibraryGridSkeleton(count: usize, #[prop(optional)] compact: bool) -> impl IntoView {
    let grid_cls = if compact {
        "mh-lib-grid mh-lib-grid--compact"
    } else {
        "mh-lib-grid"
    };
    view! {
        <div class=grid_cls aria-hidden="true">
            {(0..count)
                .map(|_| {
                    view! {
                        <div class="mh-lib-card mh-skeleton-shell">
                            <div class="af-v2-skeleton mh-lib-skeleton-poster"></div>
                            <div class="mh-lib-card-body">
                                <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--title"></span>
                                <span class="af-v2-skeleton mh-skeleton-bar mh-skeleton-bar--meta"></span>
                            </div>
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}
