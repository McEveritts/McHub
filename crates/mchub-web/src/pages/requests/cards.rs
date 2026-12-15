//! Shared poster cards, formatting helpers, and loading skeletons for Native Requests.

use leptos::prelude::*;
use mchub_models::{RequestAvailability, RequestMediaKind, RequestableTitle};

use crate::components::Chip;
use crate::icons::{Icon, IconName};

use super::is_plain_primary_click;

pub(crate) fn media_kind_icon(kind: RequestMediaKind) -> IconName {
    match kind {
        RequestMediaKind::Movie => IconName::Film,
        RequestMediaKind::Tv => IconName::Tv,
    }
}

pub(crate) fn availability_4k_short_label(avail: RequestAvailability) -> &'static str {
    match avail {
        RequestAvailability::Available => "4K",
        RequestAvailability::Pending => "4K Req",
        RequestAvailability::Processing => "4K Proc",
        RequestAvailability::PartiallyAvailable => "4K Partial",
        RequestAvailability::Blocklisted => "4K Unavail",
        RequestAvailability::Deleted => "4K Removed",
        RequestAvailability::Unknown => "",
    }
}

pub(crate) fn availability_4k_full_label(avail: RequestAvailability) -> &'static str {
    match avail {
        RequestAvailability::Available => "4K · Available",
        RequestAvailability::Pending => "4K · Requested",
        RequestAvailability::Processing => "4K · Processing",
        RequestAvailability::PartiallyAvailable => "4K · Partial",
        RequestAvailability::Blocklisted => "4K · Unavailable",
        RequestAvailability::Deleted => "4K · Removed",
        RequestAvailability::Unknown => "",
    }
}

/// Condense a list of requested season numbers into a compact human label
/// (e.g. `[1, 2, 3]` -> `"S1–S3"`, `[1, 3]` -> `"S1, S3"`, `[0, 1]` -> `"Specials, S1"`).
pub(crate) fn format_seasons_short(seasons: &[u32]) -> String {
    if seasons.is_empty() {
        return String::new();
    }
    let mut nums: Vec<u32> = seasons.to_vec();
    nums.sort_unstable();
    nums.dedup();

    let mut parts: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < nums.len() {
        if nums[i] == 0 {
            parts.push("Specials".to_string());
            i += 1;
            continue;
        }
        let start = nums[i];
        let mut end = start;
        while i + 1 < nums.len() && nums[i + 1] == end.saturating_add(1) {
            end = nums[i + 1];
            i += 1;
        }
        if start == end {
            parts.push(format!("S{start}"));
        } else if end == start.saturating_add(1) {
            parts.push(format!("S{start}, S{end}"));
        } else {
            parts.push(format!("S{start}–S{end}"));
        }
        i += 1;
    }
    parts.join(", ")
}

/// Flat AetherFlow v2 poster card linking to `/requests/{movie|tv}/{tmdb_id}`.
#[component]
pub fn RequestPosterCard(title: RequestableTitle) -> impl IntoView {
    let ctx = crate::app();
    let detail_href = format!("/requests/{}/{}", title.media_type.as_str(), title.tmdb_id);
    let nav_href = detail_href.clone();
    let poster_url = title.poster_url.filter(|u| !u.trim().is_empty());
    let title_text = title.title.clone();
    let title_attr = title_text.clone();
    let alt_text = title_text.clone();
    let icon = media_kind_icon(title.media_type);
    let kind_label = title.media_type.label();
    let sub_text = match title.year {
        Some(year) => format!("{year} · {kind_label}"),
        None => kind_label.to_string(),
    };
    let rating = title.vote_average.filter(|&r| r > 0.0);
    let avail = title.availability;
    let avail_4k = title.availability_4k;
    let show_std_badge = avail != RequestAvailability::Unknown && !avail.label().is_empty();
    let show_4k_badge = avail_4k != RequestAvailability::Unknown
        && !availability_4k_short_label(avail_4k).is_empty();
    let img_failed = RwSignal::new(false);

    view! {
        <a
            class="mh-req-card"
            href=detail_href
            on:click=move |ev| {
                if is_plain_primary_click(&ev) {
                    ev.prevent_default();
                    ctx.navigate(&nav_href);
                }
            }
        >
            <div class="mh-req-poster">
                {move || match (&poster_url, img_failed.get()) {
                    (Some(url), false) => view! {
                        <img
                            class="mh-req-poster-img"
                            src=url.clone()
                            alt=alt_text.clone()
                            loading="lazy"
                            on:error=move |_| img_failed.set(true)
                        />
                    }
                    .into_any(),
                    _ => view! {
                        <div class="mh-req-poster-fallback">
                            <Icon name=icon class="af-icon--lg" />
                            <span>{kind_label}</span>
                        </div>
                    }
                    .into_any(),
                }}
                {rating.map(|r| view! {
                    <span class="mh-lib-rating-tag" title=format!("Rated {r:.1} out of 10 on TMDB")>
                        <Icon name=IconName::Star class="af-icon--sm" />
                        <span class="af-sr-only">"Rated "</span>
                        <span>{format!("{r:.1}")}</span>
                    </span>
                })}
                {show_std_badge.then(|| view! {
                    <div class="mh-req-card-badges" class:mh-req-card-badges--rated=rating.is_some()>
                        <Chip tone=avail.tone() xs=true>{avail.label()}</Chip>
                    </div>
                })}
            </div>
            <div class="mh-req-card-body">
                <div class="mh-req-card-title" title=title_attr>{title_text}</div>
                // 4K rides the meta line as one neutral quality tag (its state is
                // announced and shown on the title page), keeping the artwork clear:
                // the top corners carry one status and the rating.
                <div class="mh-req-card-sub">
                    <span>{sub_text}</span>
                    {show_4k_badge.then(|| view! {
                        <Chip tone="neutral" xs=true class="mh-req-card-quality">
                            "4K"
                            <span class="af-sr-only">
                                {availability_4k_full_label(avail_4k).trim_start_matches("4K")}
                            </span>
                        </Chip>
                    })}
                </div>
            </div>
        </a>
    }
}

/// Loading placeholder shelf (horizontal rail or responsive poster grid).
#[component]
pub fn ShelfSkeleton(count: usize, #[prop(optional)] grid: bool) -> impl IntoView {
    let container_cls = if grid { "mh-req-grid" } else { "mh-req-rail" };
    view! {
        <div class=container_cls aria-hidden="true">
            {(0..count)
                .map(|_| {
                    view! {
                        <div class="mh-req-card mh-skeleton-shell">
                            <div class="af-v2-skeleton mh-skeleton-poster"></div>
                            <div class="mh-skeleton-body">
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

/// Loading placeholder for the title detail page.
#[component]
pub fn DetailSkeleton() -> impl IntoView {
    view! {
        <div class="mh-req-detail" aria-hidden="true">
            <div class="mh-req-hero">
                <div class="af-v2-skeleton mh-req-backdrop-frame"></div>
                <div class="mh-req-hero-panel mh-skeleton-shell">
                    <div class="mh-req-detail-poster">
                        <div class="af-v2-skeleton mh-skeleton-poster"></div>
                    </div>
                    <div class="mh-req-detail-info">
                        <div class="af-v2-skeleton mh-skeleton--title"></div>
                        <div class="af-v2-skeleton mh-skeleton--chips"></div>
                        <div class="af-v2-skeleton mh-skeleton--body"></div>
                        <div class="af-v2-skeleton mh-skeleton--body"></div>
                    </div>
                </div>
            </div>
        </div>
    }
}

/// Loading placeholder for My Requests / Approval Queue lists.
#[component]
pub fn QueueSkeleton(count: usize) -> impl IntoView {
    view! {
        <div class="mh-req-list" aria-hidden="true">
            {(0..count)
                .map(|_| view! { <div class="af-v2-skeleton mh-skeleton--row"></div> })
                .collect_view()}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::format_seasons_short;

    #[test]
    fn formats_season_lists_compactly() {
        assert_eq!(format_seasons_short(&[]), "");
        assert_eq!(format_seasons_short(&[1]), "S1");
        assert_eq!(format_seasons_short(&[2, 1]), "S1, S2");
        assert_eq!(format_seasons_short(&[1, 2, 3, 4]), "S1–S4");
        assert_eq!(
            format_seasons_short(&[0, 1, 3, 4, 5]),
            "Specials, S1, S3–S5"
        );
    }
}
