//! Accessible Movie & TV Season Picker request submission dialog (`POST /api/hub/requests`).

use std::collections::BTreeSet;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    requests_paths, CreateMediaRequestBody, RequestAvailability, RequestBootstrapResponse,
    RequestCapabilities, RequestMediaKind, RequestQuotaBucket, RequestSeasonInfo,
    RequestSeasonsSelection, RequestServerFeatures, RequestSummary, RequestTitleDetail,
    MAX_REQUEST_SEASONS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_post, focus_by_id};
use crate::components::{Callout, Chip};
use crate::dialog::trap_tab_in_id;
use crate::icons::{Icon, IconName};

use super::cards::availability_4k_full_label;
use super::{can_request_tier, is_seerr_reconnect_err, season_is_locked, RequestModalTarget};

const REQUEST_MODAL_ID: &str = "requests-submit-modal";
const REQUEST_CLOSE_ID: &str = "requests-submit-close";
const REQUEST_CANCEL_ID: &str = "requests-submit-cancel";
const REQUEST_SUBMIT_ID: &str = "requests-submit-btn";

fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into().ok())
}

fn eligible_seasons(
    detail: &RequestTitleDetail,
    features: &RequestServerFeatures,
) -> Vec<RequestSeasonInfo> {
    if detail.media_type != RequestMediaKind::Tv {
        return Vec::new();
    }
    detail
        .seasons
        .iter()
        .filter(|s| s.season_number > 0 || features.enable_special_episodes)
        .cloned()
        .collect()
}

fn default_selected_seasons(
    detail: &RequestTitleDetail,
    features: &RequestServerFeatures,
    is_4k: bool,
) -> BTreeSet<u32> {
    eligible_seasons(detail, features)
        .into_iter()
        .filter(|s| !season_is_locked(s, is_4k))
        .take(MAX_REQUEST_SEASONS)
        .map(|s| s.season_number)
        .collect()
}

fn season_lock_badge(season: &RequestSeasonInfo, is_4k: bool) -> (&'static str, &'static str) {
    if is_4k {
        let avail = season.availability_4k;
        if avail != RequestAvailability::Unknown && !availability_4k_full_label(avail).is_empty() {
            (avail.tone(), availability_4k_full_label(avail))
        } else if season.requested_4k {
            ("warn", "4K · Requested")
        } else {
            ("idle", "4K · Unavailable")
        }
    } else {
        let avail = season.availability;
        if avail != RequestAvailability::Unknown && !avail.label().is_empty() {
            (avail.tone(), avail.label())
        } else if season.requested {
            ("warn", "Requested")
        } else {
            ("idle", "Unavailable")
        }
    }
}

fn quota_bucket_for(
    boot: Option<&RequestBootstrapResponse>,
    kind: RequestMediaKind,
) -> Option<RequestQuotaBucket> {
    let q = boot?.quota.as_ref()?;
    let bucket = match kind {
        RequestMediaKind::Movie => q.movie.clone(),
        RequestMediaKind::Tv => q.tv.clone(),
    };
    (bucket.limit.is_some() || bucket.restricted).then_some(bucket)
}

fn can_auto_approve(caps: &RequestCapabilities, kind: RequestMediaKind, is_4k: bool) -> bool {
    match (kind, is_4k) {
        (RequestMediaKind::Movie, false) => caps.can_auto_approve_movie,
        (RequestMediaKind::Tv, false) => caps.can_auto_approve_tv,
        (RequestMediaKind::Movie, true) => caps.can_auto_approve_4k_movie,
        (RequestMediaKind::Tv, true) => caps.can_auto_approve_4k_tv,
    }
}

fn error_callout_meta(code: &str) -> (&'static str, &'static str) {
    match code {
        "seerr_quota_exceeded" => ("warn", "Request quota reached"),
        "seerr_already_requested" => ("accent", "Already requested"),
        "seerr_forbidden" => ("bad", "Permission required"),
        _ => ("bad", "Couldn't submit request"),
    }
}

#[component]
pub fn RequestModal(
    target: RwSignal<Option<RequestModalTarget>>,
    bootstrap: Signal<Option<RequestBootstrapResponse>>,
    on_success: Callback<RequestSummary>,
    on_reconnect_needed: Callback<()>,
) -> impl IntoView {
    let is_4k = RwSignal::new(false);
    let selected_seasons = RwSignal::new(BTreeSet::<u32>::new());
    let submitting = RwSignal::new(false);
    let modal_error = RwSignal::new(None::<(String, String)>);

    let modal_trigger = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let backdrop_pressed = StoredValue::new(false);
    let was_open = RwSignal::new(false);

    let close_modal = move || {
        if submitting.try_get_untracked().unwrap_or(false) {
            return;
        }
        let _ = target.try_set(None);
        let _ = modal_error.try_set(None);
        if let Some(Some(el)) = modal_trigger.try_get_value() {
            if el.is_connected() {
                let _ = el.focus();
            }
        }
        let _ = modal_trigger.try_set_value(None);
    };

    // Initialize tier and selectable seasons whenever a new target opens.
    Effect::new(move |_| {
        let current = target.get();
        let is_open = current.is_some();
        let prev = was_open.get_untracked();
        was_open.set(is_open);

        if let Some(t) = current {
            if !prev {
                let _ = modal_trigger.try_set_value(active_html_element());
            }
            let boot = bootstrap.get_untracked();
            let features = boot
                .as_ref()
                .map(|b| b.features.clone())
                .unwrap_or_default();
            let caps = boot
                .as_ref()
                .map(|b| b.capabilities.clone())
                .unwrap_or_default();

            let std_ok = can_request_tier(&t.detail, &features, &caps, false);
            let fourk_ok = can_request_tier(&t.detail, &features, &caps, true);
            let chosen_4k = if t.initial_4k && fourk_ok {
                true
            } else if !t.initial_4k && std_ok {
                false
            } else {
                fourk_ok && !std_ok
            };

            is_4k.set(chosen_4k);
            selected_seasons.set(default_selected_seasons(&t.detail, &features, chosen_4k));
            modal_error.set(None);
            submitting.set(false);

            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if target.try_with_untracked(Option::is_some).unwrap_or(false) {
                    focus_by_id(REQUEST_SUBMIT_ID);
                }
            });
        }
    });

    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && target.try_with_untracked(Option::is_some).unwrap_or(false) {
            ev.prevent_default();
            close_modal();
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let submit_request = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if submitting.get_untracked() {
            return;
        }
        let Some(t) = target.get_untracked() else {
            return;
        };
        let boot = bootstrap.get_untracked();
        let features = boot
            .as_ref()
            .map(|b| b.features.clone())
            .unwrap_or_default();
        let chosen_4k = is_4k.get_untracked();

        let seasons = if t.detail.media_type == RequestMediaKind::Tv {
            let seasons_list = eligible_seasons(&t.detail, &features);
            if features.partial_requests_enabled && !seasons_list.is_empty() {
                let nums: Vec<u32> = selected_seasons
                    .get_untracked()
                    .into_iter()
                    .take(MAX_REQUEST_SEASONS)
                    .collect();
                if nums.is_empty() {
                    modal_error.set(Some((
                        "validation".to_string(),
                        "Select at least one season to request.".to_string(),
                    )));
                    return;
                }
                Some(RequestSeasonsSelection::Numbers(nums))
            } else {
                Some(RequestSeasonsSelection::All)
            }
        } else {
            None
        };

        submitting.set(true);
        modal_error.set(None);

        let body = CreateMediaRequestBody {
            media_type: t.detail.media_type,
            tmdb_id: t.detail.tmdb_id,
            seasons,
            is_4k: chosen_4k,
        };

        spawn_local(async move {
            let res = api_post::<CreateMediaRequestBody, RequestSummary>(
                requests_paths::create_request(),
                &body,
            )
            .await;
            let _ = submitting.try_set(false);
            match res {
                Ok(summary) => {
                    close_modal();
                    let _ = on_success.try_run(summary);
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        close_modal();
                        let _ = on_reconnect_needed.try_run(());
                    } else {
                        let _ = modal_error.try_set(Some((err.code, err.message)));
                    }
                }
            }
        });
    };

    view! {
        <Show when=move || target.with(Option::is_some)>
            {move || {
                let Some(t) = target.get() else {
                    return ().into_any();
                };
                let detail = t.detail;
                let boot = bootstrap.get_untracked();
                let features = boot
                    .as_ref()
                    .map(|b| b.features.clone())
                    .unwrap_or_default();
                let caps = boot
                    .as_ref()
                    .map(|b| b.capabilities.clone())
                    .unwrap_or_default();

                let std_ok = can_request_tier(&detail, &features, &caps, false);
                let fourk_ok = can_request_tier(&detail, &features, &caps, true);
                let fourk_feature_on = match detail.media_type {
                    RequestMediaKind::Movie => features.movie_4k_enabled,
                    RequestMediaKind::Tv => features.series_4k_enabled,
                };
                let show_tier_toggle = fourk_feature_on
                    && (caps.can_request(detail.media_type, true) || fourk_ok);

                let quota_bucket = quota_bucket_for(boot.as_ref(), detail.media_type);
                let quota_restricted = quota_bucket
                    .as_ref()
                    .is_some_and(|b| b.restricted || b.remaining == Some(0));

                let seasons_list = eligible_seasons(&detail, &features);
                let is_tv = detail.media_type == RequestMediaKind::Tv;
                let partial_enabled = features.partial_requests_enabled;

                let title_display = match detail.year {
                    Some(y) => format!("{} ({y})", detail.title),
                    None => detail.title.clone(),
                };
                let detail_for_std_toggle = detail.clone();
                let detail_for_4k_toggle = detail.clone();
                let features_for_std_toggle = features.clone();
                let features_for_4k_toggle = features.clone();
                let seasons_for_select_all = seasons_list.clone();
                let seasons_for_counts = seasons_list.clone();
                let caps_for_sub = caps.clone();
                let media_kind = detail.media_type;

                let submit_disabled = move || {
                    if submitting.get() || quota_restricted {
                        return true;
                    }
                    let tier_ok = if is_4k.get() { fourk_ok } else { std_ok };
                    if !tier_ok {
                        return true;
                    }
                    if is_tv && partial_enabled && !seasons_for_counts.is_empty() {
                        selected_seasons.with(BTreeSet::is_empty)
                    } else {
                        false
                    }
                };

                view! {
                    <div
                        class="mh-backdrop"
                        on:pointerdown=move |ev| {
                            let on_backdrop = ev.target().is_some()
                                && ev.target() == ev.current_target();
                            backdrop_pressed.set_value(on_backdrop);
                        }
                        on:click=move |ev| {
                            let on_backdrop = ev.target().is_some()
                                && ev.target() == ev.current_target();
                            let pressed = backdrop_pressed.get_value();
                            backdrop_pressed.set_value(false);
                            if on_backdrop && pressed {
                                close_modal();
                            }
                        }
                    >
                        <div
                            id=REQUEST_MODAL_ID
                            class="mh-modal"
                            role="dialog"
                            aria-modal="true"
                            aria-labelledby="requests-submit-title"
                            aria-describedby="requests-submit-sub"
                            on:keydown=move |ev| trap_tab_in_id(&ev, REQUEST_MODAL_ID)
                        >
                            <div class="mh-dialog-head">
                                <div>
                                    <h2 id="requests-submit-title" class="mh-dialog-title">
                                        {format!("Request {title_display}")}
                                    </h2>
                                    <p id="requests-submit-sub" class="mh-dialog-sub">
                                        {move || {
                                            if can_auto_approve(&caps_for_sub, media_kind, is_4k.get()) {
                                                "Your request will be automatically approved."
                                            } else {
                                                "Your request will be sent to an admin for approval."
                                            }
                                        }}
                                    </p>
                                </div>
                                <button
                                    id=REQUEST_CLOSE_ID
                                    type="button"
                                    class="af-v2-icon-btn"
                                    data-variant="ghost"
                                    aria-label="Close"
                                    aria-disabled=move || submitting.get().then_some("true")
                                    on:click=move |_| close_modal()
                                >
                                    <Icon name=IconName::X class="af-icon" />
                                </button>
                            </div>

                            <form class="mh-drawer-form" on:submit=submit_request novalidate=true>
                                <div class="mh-dialog-body">
                                    {move || {
                                        modal_error.get().map(|(code, msg)| {
                                            let (tone, title) = error_callout_meta(&code);
                                            view! { <Callout tone=tone title=title body=msg /> }
                                        })
                                    }}

                                    {show_tier_toggle.then(|| {
                                        let d_std = detail_for_std_toggle.clone();
                                        let d_4k = detail_for_4k_toggle.clone();
                                        let f_std = features_for_std_toggle.clone();
                                        let f_4k = features_for_4k_toggle.clone();
                                        view! {
                                            <div class="af-v2-field">
                                                <span class="af-v2-label" id="requests-tier-label">
                                                    "Quality"
                                                </span>
                                                <div
                                                    class="af-v2-seg mh-req-tier-toggle"
                                                    role="group"
                                                    aria-labelledby="requests-tier-label"
                                                >
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            if !is_4k.get() {
                                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                                            } else {
                                                                "af-v2-seg-btn"
                                                            }
                                                        }
                                                        disabled=!std_ok
                                                        aria-pressed=move || (!is_4k.get()).to_string()
                                                        on:click=move |_| {
                                                            if std_ok && is_4k.get_untracked() {
                                                                is_4k.set(false);
                                                                selected_seasons.set(default_selected_seasons(&d_std, &f_std, false));
                                                                modal_error.set(None);
                                                            }
                                                        }
                                                    >
                                                        "Standard"
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            if is_4k.get() {
                                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                                            } else {
                                                                "af-v2-seg-btn"
                                                            }
                                                        }
                                                        disabled=!fourk_ok
                                                        aria-pressed=move || is_4k.get().to_string()
                                                        on:click=move |_| {
                                                            if fourk_ok && !is_4k.get_untracked() {
                                                                is_4k.set(true);
                                                                selected_seasons.set(default_selected_seasons(&d_4k, &f_4k, true));
                                                                modal_error.set(None);
                                                            }
                                                        }
                                                    >
                                                        "4K"
                                                    </button>
                                                </div>
                                            </div>
                                        }
                                    })}

                                    {is_tv.then(|| {
                                        if partial_enabled && !seasons_list.is_empty() {
                                            let all_seasons = seasons_list.clone();
                                            let select_all_for_disabled = seasons_for_select_all.clone();
                                            let select_all_for_btn = seasons_for_select_all.clone();
                                            let select_all_disabled = move || {
                                                let tier_4k = is_4k.get();
                                                let requestable: Vec<u32> = select_all_for_disabled
                                                    .iter()
                                                    .filter(|s| !season_is_locked(s, tier_4k))
                                                    .take(MAX_REQUEST_SEASONS)
                                                    .map(|s| s.season_number)
                                                    .collect();
                                                requestable.is_empty()
                                                    || selected_seasons.with(|set| {
                                                        requestable.iter().all(|n| set.contains(n))
                                                    })
                                            };
                                            let clear_disabled = move || {
                                                selected_seasons.with(BTreeSet::is_empty)
                                            };
                                            view! {
                                                <div class="mh-req-season-picker">
                                                    <div class="mh-req-season-picker-head">
                                                        <span class="af-v2-label">
                                                            {move || {
                                                                let sel_count = selected_seasons.with(BTreeSet::len);
                                                                format!("Seasons · {sel_count} selected")
                                                            }}
                                                        </span>
                                                        <div class="mh-req-actions-bar">
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                data-variant="ghost"
                                                                disabled=select_all_disabled
                                                                on:click=move |_| {
                                                                    let tier_4k = is_4k.get_untracked();
                                                                    let next: BTreeSet<u32> = select_all_for_btn
                                                                        .iter()
                                                                        .filter(|s| !season_is_locked(s, tier_4k))
                                                                        .take(MAX_REQUEST_SEASONS)
                                                                        .map(|s| s.season_number)
                                                                        .collect();
                                                                    selected_seasons.set(next);
                                                                    modal_error.set(None);
                                                                }
                                                            >
                                                                "Select all"
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                data-variant="ghost"
                                                                disabled=clear_disabled
                                                                on:click=move |_| {
                                                                    selected_seasons.set(BTreeSet::new());
                                                                }
                                                            >
                                                                "Clear"
                                                            </button>
                                                        </div>
                                                    </div>

                                                    <div class="mh-req-season-picker-list af-v2-scroll">
                                                        {all_seasons
                                                            .into_iter()
                                                            .map(|season| {
                                                                let num = season.season_number;
                                                                let name = season.name.clone();
                                                                let eps_meta = if season.episode_count == 1 {
                                                                    "· 1 episode".to_string()
                                                                } else {
                                                                    format!("· {} episodes", season.episode_count)
                                                                };
                                                                let std_locked = season_is_locked(&season, false);
                                                                let fourk_locked = season_is_locked(&season, true);
                                                                let std_badge = season_lock_badge(&season, false);
                                                                let fourk_badge = season_lock_badge(&season, true);
                                                                let locked = move || {
                                                                    if is_4k.get() {
                                                                        fourk_locked
                                                                    } else {
                                                                        std_locked
                                                                    }
                                                                };
                                                                view! {
                                                                    <label
                                                                        class=move || {
                                                                            if locked() {
                                                                                "mh-req-season-check mh-req-season-check--disabled"
                                                                            } else {
                                                                                "mh-req-season-check"
                                                                            }
                                                                        }
                                                                        data-disabled=move || locked().then_some("true")
                                                                    >
                                                                        <input
                                                                            type="checkbox"
                                                                            disabled=locked
                                                                            prop:checked=move || {
                                                                                !locked() && selected_seasons.with(|set| set.contains(&num))
                                                                            }
                                                                            on:change=move |ev| {
                                                                                let checked = ev
                                                                                    .target()
                                                                                    .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                                                                                    .is_some_and(|el| el.checked());
                                                                                selected_seasons.update(|set| {
                                                                                    if checked {
                                                                                        if set.len() < MAX_REQUEST_SEASONS {
                                                                                            set.insert(num);
                                                                                        }
                                                                                    } else {
                                                                                        set.remove(&num);
                                                                                    }
                                                                                });
                                                                                modal_error.set(None);
                                                                            }
                                                                        />
                                                                        <span class="mh-req-season-check-main">
                                                                            <span class="mh-req-season-check-label">{name}</span>
                                                                            <span class="mh-req-season-check-meta">{eps_meta}</span>
                                                                        </span>
                                                                        {move || {
                                                                            if locked() {
                                                                                let (tone, lbl) = if is_4k.get() {
                                                                                    fourk_badge
                                                                                } else {
                                                                                    std_badge
                                                                                };
                                                                                view! {
                                                                                    <span class="mh-req-season-check-status">
                                                                                        <Chip tone=tone xs=true>{lbl}</Chip>
                                                                                    </span>
                                                                                }
                                                                                .into_any()
                                                                            } else {
                                                                                ().into_any()
                                                                            }
                                                                        }}
                                                                    </label>
                                                                }
                                                            })
                                                            .collect_view()}
                                                    </div>
                                                </div>
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <Callout
                                                    tone="accent"
                                                    title="All seasons included"
                                                    body="This server requests all available seasons together."
                                                />
                                            }
                                            .into_any()
                                        }
                                    })}

                                    {quota_bucket.map(|b| {
                                        let kind_noun = match detail.media_type {
                                            RequestMediaKind::Movie => "movie",
                                            RequestMediaKind::Tv => "TV",
                                        };
                                        let window_suffix = b
                                            .days
                                            .map(|d| format!(" per {d} days"))
                                            .unwrap_or_default();
                                        if b.restricted || b.remaining == Some(0) {
                                            let body = match b.limit {
                                                Some(limit) => format!(
                                                    "You've used {} of {limit} {kind_noun} requests{window_suffix}.",
                                                    b.used
                                                ),
                                                None => format!(
                                                    "You've reached your {kind_noun} request quota."
                                                ),
                                            };
                                            view! {
                                                <Callout
                                                    tone="warn"
                                                    title="Request quota reached"
                                                    body=body
                                                />
                                            }
                                            .into_any()
                                        } else if let Some(limit) = b.limit {
                                            let rem = b
                                                .remaining
                                                .unwrap_or_else(|| limit.saturating_sub(b.used));
                                            let note = format!(
                                                "{rem} of {limit} {kind_noun} requests remaining{window_suffix}."
                                            );
                                            view! {
                                                <p class="mh-req-meta">{note}</p>
                                            }
                                            .into_any()
                                        } else {
                                            ().into_any()
                                        }
                                    })}
                                </div>

                                <div class="mh-dialog-foot">
                                    <button
                                        id=REQUEST_CANCEL_ID
                                        type="button"
                                        class="af-v2-btn"
                                        data-variant="ghost"
                                        aria-disabled=move || submitting.get().then_some("true")
                                        on:click=move |_| close_modal()
                                    >
                                        "Cancel"
                                    </button>
                                    <button
                                        id=REQUEST_SUBMIT_ID
                                        type="submit"
                                        class="af-v2-btn-primary"
                                        disabled=submit_disabled
                                    >
                                        <Icon name=IconName::Send class="af-icon--sm" />
                                        <span>
                                            {move || {
                                                if submitting.get() {
                                                    "Submitting…"
                                                } else if is_4k.get() {
                                                    "Request 4K"
                                                } else {
                                                    "Submit request"
                                                }
                                            }}
                                        </span>
                                    </button>
                                </div>
                            </form>
                        </div>
                    </div>
                }
                .into_any()
            }}
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{RequestQuota, SeerrStatus};

    fn sample_tv_detail() -> RequestTitleDetail {
        RequestTitleDetail {
            tmdb_id: 95396,
            media_type: RequestMediaKind::Tv,
            title: "Severance".to_string(),
            original_title: None,
            tagline: None,
            overview: String::new(),
            release_date: None,
            year: Some(2022),
            runtime_mins: None,
            status_text: None,
            vote_average: None,
            content_rating: None,
            genres: Vec::new(),
            poster_url: None,
            backdrop_url: None,
            availability: RequestAvailability::PartiallyAvailable,
            availability_4k: RequestAvailability::Unknown,
            watch_item_id: None,
            trailer_url: None,
            number_of_seasons: Some(2),
            number_of_episodes: Some(19),
            seasons: vec![
                RequestSeasonInfo {
                    season_number: 0,
                    name: "Specials".to_string(),
                    episode_count: 1,
                    air_date: None,
                    overview: String::new(),
                    poster_url: None,
                    availability: RequestAvailability::Unknown,
                    availability_4k: RequestAvailability::Unknown,
                    requested: false,
                    requested_4k: false,
                },
                RequestSeasonInfo {
                    season_number: 1,
                    name: "Season 1".to_string(),
                    episode_count: 9,
                    air_date: None,
                    overview: String::new(),
                    poster_url: None,
                    availability: RequestAvailability::Available,
                    availability_4k: RequestAvailability::Unknown,
                    requested: true,
                    requested_4k: false,
                },
                RequestSeasonInfo {
                    season_number: 2,
                    name: "Season 2".to_string(),
                    episode_count: 10,
                    air_date: None,
                    overview: String::new(),
                    poster_url: None,
                    availability: RequestAvailability::Unknown,
                    availability_4k: RequestAvailability::Pending,
                    requested: false,
                    requested_4k: true,
                },
            ],
            cast: Vec::new(),
            requests: Vec::new(),
        }
    }

    #[test]
    fn default_selected_seasons_respects_specials_and_per_tier_locks() {
        let detail = sample_tv_detail();
        let mut features = RequestServerFeatures::default();
        assert_eq!(
            default_selected_seasons(&detail, &features, false),
            BTreeSet::from([2])
        );
        assert_eq!(
            default_selected_seasons(&detail, &features, true),
            BTreeSet::from([1])
        );

        features.enable_special_episodes = true;
        assert_eq!(
            default_selected_seasons(&detail, &features, false),
            BTreeSet::from([0, 2])
        );
        assert_eq!(
            default_selected_seasons(&detail, &features, true),
            BTreeSet::from([0, 1])
        );
    }

    #[test]
    fn quota_bucket_and_auto_approve_match_media_kind_and_tier() {
        let boot = RequestBootstrapResponse {
            status: SeerrStatus {
                configured: true,
                connected: true,
                username: Some("alex".to_string()),
                email: None,
                demo_mode: false,
                proxy_url: "/requests".to_string(),
                public_url: None,
                last_error: None,
            },
            seerr_user_id: Some(2),
            capabilities: RequestCapabilities {
                can_auto_approve_movie: true,
                can_auto_approve_4k_tv: true,
                ..Default::default()
            },
            quota: Some(RequestQuota {
                movie: RequestQuotaBucket {
                    days: Some(7),
                    limit: Some(5),
                    used: 2,
                    remaining: Some(3),
                    restricted: false,
                },
                tv: RequestQuotaBucket::default(),
            }),
            features: RequestServerFeatures::default(),
            counts: None,
        };
        assert_eq!(
            quota_bucket_for(Some(&boot), RequestMediaKind::Movie).and_then(|b| b.remaining),
            Some(3)
        );
        assert!(quota_bucket_for(Some(&boot), RequestMediaKind::Tv).is_none());
        assert!(can_auto_approve(
            &boot.capabilities,
            RequestMediaKind::Movie,
            false
        ));
        assert!(!can_auto_approve(
            &boot.capabilities,
            RequestMediaKind::Movie,
            true
        ));
        assert!(!can_auto_approve(
            &boot.capabilities,
            RequestMediaKind::Tv,
            false
        ));
        assert!(can_auto_approve(
            &boot.capabilities,
            RequestMediaKind::Tv,
            true
        ));
    }
}
