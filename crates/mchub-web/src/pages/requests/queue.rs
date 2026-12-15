//! My Requests (`/requests/mine`), Admin Approval Queue (`/requests/queue`), and shared request rows.

use std::collections::HashSet;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    is_safe_media_id, requests_paths, MediaRequestStatus, RequestAvailability,
    RequestDeleteResponse, RequestMediaKind, RequestSummary, RequestsFilter, RequestsListResponse,
    UserSummary,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_post_empty, clean_display_name, fmt_relative_time, focus_by_id,
    get_json_cancellable, RequestCanceler,
};
use crate::components::{Avatar, Callout, Chip, EmptyState};
use crate::icons::{Icon, IconName};

use super::cards::{format_seasons_short, media_kind_icon, QueueSkeleton};
use super::{is_plain_primary_click, is_seerr_reconnect_err};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueMode {
    Mine,
    AdminQueue,
}

const QUEUE_FILTERS: [RequestsFilter; 7] = [
    RequestsFilter::All,
    RequestsFilter::Pending,
    RequestsFilter::Approved,
    RequestsFilter::Processing,
    RequestsFilter::Available,
    RequestsFilter::Declined,
    RequestsFilter::Failed,
];

fn dedup_requests(items: Vec<RequestSummary>) -> Vec<RequestSummary> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.id) {
            out.push(item);
        }
    }
    out
}

fn append_unique_requests(target: &mut Vec<RequestSummary>, incoming: Vec<RequestSummary>) {
    let mut seen: HashSet<u64> = target.iter().map(|r| r.id).collect();
    for item in incoming {
        if seen.insert(item.id) {
            target.push(item);
        }
    }
}

/// Queue posters are 56px wide: ask the artwork proxy for TMDB's 154px
/// rendition instead of the card-size poster.
fn thumb_poster_url(url: &str) -> String {
    const PROXY: &str = "/api/hub/requests/image/";
    url.strip_prefix(PROXY)
        .and_then(|rest| rest.split_once('/'))
        .map_or_else(
            || url.to_string(),
            |(_, file)| format!("{PROXY}w154/{file}"),
        )
}

fn requester_user_summary(req: &RequestSummary) -> UserSummary {
    let avatar_url = req
        .requested_by_avatar_url
        .clone()
        .filter(|u| !u.trim().is_empty());
    UserSummary {
        id: req.requested_by_user_id.clone().unwrap_or_default(),
        username: req.requested_by_name.clone(),
        display_name: req.requested_by_name.clone(),
        is_admin: false,
        has_avatar: avatar_url.is_some(),
        avatar_url,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowAction {
    Approve,
    Decline,
    Retry,
    Cancel,
    Delete,
}

/// Reusable request row rendered in My Requests, Approval Queue, and Title Detail.
#[component]
pub(crate) fn RequestRow(
    req: RequestSummary,
    #[prop(optional)] compact: bool,
    #[prop(default = true)] show_requester: bool,
    on_mutated: Callback<()>,
    on_reconnect_needed: Callback<()>,
) -> impl IntoView {
    let ctx = crate::app();
    let busy = RwSignal::new(false);
    let poster_failed = RwSignal::new(false);
    let confirming_delete = RwSignal::new(false);

    let req_id = req.id;
    let confirm_del_id = format!("mh-req-del-confirm-{req_id}");
    let detail_href = format!("/requests/{}/{}", req.media_type.as_str(), req.tmdb_id);
    let poster_href = detail_href.clone();
    let poster_nav = detail_href.clone();
    let title_nav = detail_href.clone();
    let poster_url = req
        .poster_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .map(thumb_poster_url);
    let title_text = req.title.clone();
    let poster_alt = title_text.clone();
    let kind_icon = media_kind_icon(req.media_type);
    let kind_label = req.media_type.label();
    let media_type = req.media_type;

    let seasons_summary = format_seasons_short(&req.seasons);
    let created_rel = fmt_relative_time(&req.created_at);
    let requester_user = requester_user_summary(&req);
    let requester_label = clean_display_name(&req.requested_by_name);

    let status = req.status;
    let avail = req.availability;
    let avail_chip: Option<(&'static str, &'static str)> = if compact
        || avail == RequestAvailability::Unknown
        || avail.label().is_empty()
        || avail.label() == status.label()
        || avail == RequestAvailability::Pending
        || (status == MediaRequestStatus::Approved && avail == RequestAvailability::Processing)
        || (status == MediaRequestStatus::Completed && avail == RequestAvailability::Available)
    {
        None
    } else if avail == RequestAvailability::PartiallyAvailable {
        Some((avail.tone(), "In library: Partial"))
    } else {
        Some((avail.tone(), avail.label()))
    };

    let watch_id = req.watch_item_id.clone().filter(|id| is_safe_media_id(id));
    let watch_label = if avail == RequestAvailability::PartiallyAvailable {
        "Watch available"
    } else {
        "Watch"
    };
    let watch_aria =
        if avail == RequestAvailability::PartiallyAvailable && media_type == RequestMediaKind::Tv {
            format!("Watch available episodes of {title_text}")
        } else if avail == RequestAvailability::PartiallyAvailable {
            format!("Watch available for {title_text}")
        } else {
            format!("Watch {title_text}")
        };
    let approve_aria = format!("Approve request for {title_text}");
    let decline_aria = format!("Decline request for {title_text}");
    let retry_aria = format!("Retry request for {title_text}");
    let cancel_aria = format!("Cancel request for {title_text}");
    let delete_aria = format!("Delete request for {title_text}");
    let confirm_delete_aria = format!("Confirm delete request for {title_text}");
    let cancel_delete_aria = format!("Cancel deleting request for {title_text}");

    let can_approve = req.can_approve;
    let can_decline = req.can_decline;
    let can_retry = req.can_retry;
    let can_cancel = req.can_cancel;
    let can_delete = req.can_delete && !req.can_cancel;

    let run_action = move |action: RowAction| {
        if busy.get_untracked() {
            return;
        }
        let _ = confirming_delete.try_set(false);
        busy.set(true);
        spawn_local(async move {
            let outcome: Result<&'static str, crate::api::ApiErr> = match action {
                RowAction::Approve => {
                    api_post_empty::<RequestSummary>(&requests_paths::approve_request(req_id))
                        .await
                        .map(|_| "Request approved.")
                }
                RowAction::Decline => {
                    api_post_empty::<RequestSummary>(&requests_paths::decline_request(req_id))
                        .await
                        .map(|_| "Request declined.")
                }
                RowAction::Retry => {
                    api_post_empty::<RequestSummary>(&requests_paths::retry_request(req_id))
                        .await
                        .map(|_| "Retrying request…")
                }
                RowAction::Cancel => {
                    api_delete::<RequestDeleteResponse>(&requests_paths::delete_request(req_id))
                        .await
                        .map(|_| "Request cancelled.")
                }
                RowAction::Delete => {
                    api_delete::<RequestDeleteResponse>(&requests_paths::delete_request(req_id))
                        .await
                        .map(|_| "Request deleted.")
                }
            };
            let _ = busy.try_set(false);
            match outcome {
                Ok(msg) => {
                    ctx.show_toast("ok", msg);
                    let _ = on_mutated.try_run(());
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        let _ = on_reconnect_needed.try_run(());
                    } else {
                        ctx.show_toast("bad", err.message);
                    }
                }
            }
        });
    };

    let mut meta_parts: Vec<String> = Vec::new();
    if !compact {
        meta_parts.push(kind_label.to_string());
        if let Some(year) = req.year {
            meta_parts.push(year.to_string());
        }
    }
    if !seasons_summary.is_empty() {
        meta_parts.push(seasons_summary);
    }
    if !created_rel.is_empty() && created_rel != "—" {
        meta_parts.push(created_rel);
    }
    let meta_line = meta_parts.join(" · ");

    view! {
        <article class="mh-req-row">
            {(!compact).then(|| {
                let p_url = poster_url.clone();
                let p_alt = poster_alt.clone();
                let p_aria = format!("Open {p_alt}");
                let p_href = poster_href.clone();
                let p_nav = poster_nav.clone();
                view! {
                    <a
                        class="mh-req-row-poster"
                        href=p_href
                        aria-label=p_aria
                        on:click=move |ev| {
                            if is_plain_primary_click(&ev) {
                                ev.prevent_default();
                                ctx.navigate(&p_nav);
                            }
                        }
                    >
                        {move || match (&p_url, poster_failed.get()) {
                            (Some(url), false) => view! {
                                <img
                                    class="mh-req-poster-img"
                                    src=url.clone()
                                    alt=p_alt.clone()
                                    loading="lazy"
                                    on:error=move |_| poster_failed.set(true)
                                />
                            }
                            .into_any(),
                            _ => view! {
                                <div class="mh-req-poster-fallback">
                                    <Icon name=kind_icon class="af-icon" />
                                </div>
                            }
                            .into_any(),
                        }}
                    </a>
                }
            })}

            <div class="mh-req-row-main">
                <div class="mh-req-row-head">
                    {(!compact).then(|| {
                        let t_href = detail_href.clone();
                        let t_nav = title_nav.clone();
                        let t_text = title_text.clone();
                        view! {
                            <a
                                class="mh-req-row-title"
                                href=t_href
                                on:click=move |ev| {
                                    if is_plain_primary_click(&ev) {
                                        ev.prevent_default();
                                        ctx.navigate(&t_nav);
                                    }
                                }
                            >
                                {t_text}
                            </a>
                        }
                    })}
                    <div class="mh-req-row-badges">
                        {req.is_4k.then(|| view! {
                            <Chip tone="" class="mh-req-chip-4k" xs=true>"4K"</Chip>
                        })}
                        <Chip tone=status.tone() xs=true>{status.label()}</Chip>
                        {avail_chip.map(|(tone, label)| view! {
                            <Chip tone=tone xs=true>{label}</Chip>
                        })}
                    </div>
                </div>

                {(!meta_line.is_empty()).then(|| view! {
                    <div class="mh-req-row-meta">{meta_line}</div>
                })}

                {show_requester.then(|| view! {
                    <div class="mh-req-row-requester">
                        <Avatar user=requester_user size="sm" />
                        <span>{format!("Requested by {requester_label}")}</span>
                    </div>
                })}
            </div>

            <div class="mh-req-row-actions">
                {(!compact)
                    .then(|| watch_id.clone())
                    .flatten()
                    .map(|id| {
                        let watch_href = format!("/watch/{id}");
                        let id_click = id.clone();
                        let w_aria = watch_aria.clone();
                        view! {
                            <a
                                class="af-v2-btn af-v2-btn--sm"
                                href=watch_href
                                aria-label=w_aria
                                on:click=move |ev| {
                                    if is_plain_primary_click(&ev) {
                                        ev.prevent_default();
                                        ctx.open_watch(&id_click);
                                    }
                                }
                            >
                                <Icon name=IconName::Play class="af-icon--sm" />
                                <span>{watch_label}</span>
                            </a>
                        }
                    })}
                {can_approve.then(|| {
                    let a_aria = approve_aria.clone();
                    view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-tone="ok"
                            aria-label=a_aria
                            disabled=move || busy.get()
                            on:click=move |_| run_action(RowAction::Approve)
                        >
                            <Icon name=IconName::Check class="af-icon--sm" />
                            <span>"Approve"</span>
                        </button>
                    }
                })}
                {can_decline.then(|| {
                    let d_aria = decline_aria.clone();
                    view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm mh-req-decline-btn"
                            aria-label=d_aria
                            disabled=move || busy.get()
                            on:click=move |_| run_action(RowAction::Decline)
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                            <span>"Decline"</span>
                        </button>
                    }
                })}
                {can_retry.then(|| {
                    let r_aria = retry_aria.clone();
                    view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-variant="ghost"
                            aria-label=r_aria
                            disabled=move || busy.get()
                            on:click=move |_| run_action(RowAction::Retry)
                        >
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            <span>"Retry"</span>
                        </button>
                    }
                })}
                {can_cancel.then(|| {
                    let c_aria = cancel_aria.clone();
                    view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-variant="ghost"
                            data-tone="bad"
                            aria-label=c_aria
                            disabled=move || busy.get()
                            on:click=move |_| run_action(RowAction::Cancel)
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                            <span>"Cancel"</span>
                        </button>
                    }
                })}
                {can_delete.then(|| {
                    let del_aria = delete_aria.clone();
                    let conf_aria = confirm_delete_aria.clone();
                    let keep_aria = cancel_delete_aria.clone();
                    let conf_id = confirm_del_id.clone();
                    view! {
                        {move || {
                            if confirming_delete.get() {
                                let c_aria = conf_aria.clone();
                                let k_aria = keep_aria.clone();
                                let c_id = conf_id.clone();
                                view! {
                                    <span
                                        class="mh-req-row-confirm"
                                        on:keydown=move |ev: web_sys::KeyboardEvent| {
                                            if ev.key() == "Escape" {
                                                ev.prevent_default();
                                                confirming_delete.set(false);
                                            }
                                        }
                                        on:focusout=move |ev: web_sys::FocusEvent| {
                                            if let Some(next) = ev
                                                .related_target()
                                                .and_then(|rt| rt.dyn_into::<web_sys::Node>().ok())
                                            {
                                                let stays_inside = ev
                                                    .current_target()
                                                    .and_then(|ct| ct.dyn_into::<web_sys::Node>().ok())
                                                    .is_some_and(|container| container.contains(Some(&next)));
                                                if !stays_inside {
                                                    confirming_delete.set(false);
                                                }
                                            }
                                        }
                                    >
                                        <button
                                            id=c_id
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-tone="bad"
                                            aria-label=c_aria
                                            disabled=move || busy.get()
                                            on:click=move |_| {
                                                confirming_delete.set(false);
                                                run_action(RowAction::Delete);
                                            }
                                        >
                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                            <span>"Confirm delete"</span>
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            aria-label=k_aria
                                            disabled=move || busy.get()
                                            on:click=move |_| confirming_delete.set(false)
                                        >
                                            <span>"Cancel"</span>
                                        </button>
                                    </span>
                                }
                                .into_any()
                            } else {
                                let d_aria = del_aria.clone();
                                let focus_id = conf_id.clone();
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-icon-btn af-v2-icon-btn--sm mh-req-delete-btn"
                                        aria-label=d_aria
                                        title="Delete request"
                                        disabled=move || busy.get()
                                        on:click=move |_| {
                                            confirming_delete.set(true);
                                            let target_id = focus_id.clone();
                                            spawn_local(async move {
                                                TimeoutFuture::new(0).await;
                                                if confirming_delete.try_get_untracked().unwrap_or(false) {
                                                    focus_by_id(&target_id);
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                                    </button>
                                }
                                .into_any()
                            }
                        }}
                    }
                })}
            </div>
        </article>
    }
}

/// The status filter for My requests and the approval queue. The requests page
/// renders it in its toolbar, on the search field's row.
#[component]
pub fn QueueStatusSeg(filter: RwSignal<RequestsFilter>) -> impl IntoView {
    view! {
        <div class="af-v2-seg mh-req-status-seg" role="group" aria-label="Filter requests by status">
            {QUEUE_FILTERS
                .into_iter()
                .map(|choice| {
                    view! {
                        <button
                            type="button"
                            class=move || {
                                if filter.get() == choice {
                                    "af-v2-seg-btn af-v2-seg-btn--active"
                                } else {
                                    "af-v2-seg-btn"
                                }
                            }
                            aria-pressed=move || (filter.get() == choice).to_string()
                            on:click=move |_| filter.set(choice)
                        >
                            {choice.label()}
                        </button>
                    }
                })
                .collect_view()}
        </div>
    }
}

/// Paginated list of either the viewer's own requests or the admin approval queue.
///
/// The page owns the status `filter` so its toolbar can show [`QueueStatusSeg`]
/// beside the search field; this view raises `filters_shown` while it wants
/// that control (it steps aside when there are no requests at all).
#[component]
pub fn RequestsQueueView(
    mode: QueueMode,
    filter: RwSignal<RequestsFilter>,
    filters_shown: RwSignal<bool>,
    refresh_nonce: RwSignal<u64>,
    on_mutated: Callback<()>,
    on_reconnect_needed: Callback<()>,
) -> impl IntoView {
    let ctx = crate::app();
    let initial_filter = match mode {
        QueueMode::Mine => RequestsFilter::All,
        QueueMode::AdminQueue => RequestsFilter::Pending,
    };
    // Every visit starts on the view's own default filter.
    filter.set(initial_filter);
    let items = RwSignal::new(Vec::<RequestSummary>::new());
    let page = RwSignal::new(1u32);
    let total_pages = RwSignal::new(1u32);
    let total_results = RwSignal::new(0u64);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let error = RwSignal::new(None::<(String, String)>);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = canceler.try_with_value(RequestCanceler::abort);
    });

    let fetch_page = move |active_filter: RequestsFilter, target_page: u32, append: bool| {
        if append {
            let _ = loading_more.try_set(true);
        } else {
            let _ = loading_more.try_set(false);
            if items.try_with_untracked(Vec::is_empty).unwrap_or(true) {
                let _ = loading.try_set(true);
            }
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        let url = match mode {
            QueueMode::Mine => requests_paths::my_requests(active_filter, target_page),
            QueueMode::AdminQueue => requests_paths::queue(active_filter, target_page),
        };
        spawn_local(async move {
            let Some(res) = get_json_cancellable::<RequestsListResponse>(&url, &c).await else {
                return;
            };
            let _ = loading.try_set(false);
            let _ = loading_more.try_set(false);
            match res {
                Ok(resp) => {
                    let _ = page.try_set(resp.page.max(1));
                    let _ = total_pages.try_set(resp.total_pages.max(1));
                    let _ = total_results.try_set(resp.total_results);
                    if append {
                        let _ = items.try_update(|list| append_unique_requests(list, resp.results));
                    } else {
                        let _ = items.try_set(dedup_requests(resp.results));
                    }
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        let _ = on_reconnect_needed.try_run(());
                    } else {
                        let _ = error.try_set(Some((err.code, err.message)));
                    }
                }
            }
        });
    };

    let refresh_pages = move |active_filter: RequestsFilter, max_page: u32| {
        let target_pages = max_page.clamp(1, 10);
        if target_pages <= 1 {
            fetch_page(active_filter, 1, false);
            return;
        }
        let _ = loading_more.try_set(false);
        if items.try_with_untracked(Vec::is_empty).unwrap_or(true) {
            let _ = loading.try_set(true);
        }
        let _ = error.try_set(None);
        let Some(c) = canceler.try_get_value() else {
            return;
        };
        spawn_local(async move {
            let mut acc: Vec<RequestSummary> = Vec::new();
            let mut final_page = 1u32;
            let mut final_total_pages = 1u32;
            let mut final_total_results = 0u64;
            for p in 1..=target_pages {
                let url = match mode {
                    QueueMode::Mine => requests_paths::my_requests(active_filter, p),
                    QueueMode::AdminQueue => requests_paths::queue(active_filter, p),
                };
                let Some(res) = get_json_cancellable::<RequestsListResponse>(&url, &c).await else {
                    return;
                };
                match res {
                    Ok(resp) => {
                        final_page = resp.page.max(1);
                        final_total_pages = resp.total_pages.max(1);
                        final_total_results = resp.total_results;
                        let empty_page = resp.results.is_empty();
                        append_unique_requests(&mut acc, resp.results);
                        if empty_page || final_page >= final_total_pages {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = loading.try_set(false);
                        if is_seerr_reconnect_err(&err) {
                            let _ = on_reconnect_needed.try_run(());
                        } else {
                            let _ = error.try_set(Some((err.code, err.message)));
                        }
                        return;
                    }
                }
            }
            let _ = loading.try_set(false);
            let _ = page.try_set(final_page);
            let _ = total_pages.try_set(final_total_pages);
            let _ = total_results.try_set(final_total_results);
            let _ = items.try_set(acc);
        });
    };

    let last_filter = RwSignal::new(None::<RequestsFilter>);
    Effect::new(move |_| {
        let active_filter = filter.get();
        let _nonce = refresh_nonce.get();
        let changed = last_filter.get_untracked() != Some(active_filter);
        last_filter.set(Some(active_filter));
        if changed {
            items.set(Vec::new());
            page.set(1);
            total_pages.set(1);
            total_results.set(0);
            fetch_page(active_filter, 1, false);
        } else {
            refresh_pages(active_filter, page.get_untracked());
        }
    });

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum QueueState {
        Skeleton,
        Forbidden,
        Failed,
        EmptyFiltered,
        Empty,
        Rows,
    }

    let queue_state = Memo::new(move |_| {
        let empty = items.with(Vec::is_empty);
        if loading.get() && empty {
            QueueState::Skeleton
        } else if empty {
            if let Some((ref code, _)) = error.get() {
                if code == "seerr_forbidden" {
                    QueueState::Forbidden
                } else {
                    QueueState::Failed
                }
            } else if filter.get() != RequestsFilter::All {
                QueueState::EmptyFiltered
            } else {
                QueueState::Empty
            }
        } else {
            QueueState::Rows
        }
    });

    // With no requests at all there is nothing to filter, so the status filters
    // step aside for the empty state (a filtered empty view keeps them).
    let show_filters = Memo::new(move |_| queue_state.get() != QueueState::Empty);
    Effect::new(move |_| filters_shown.set(show_filters.get()));
    on_cleanup(move || {
        let _ = filters_shown.try_set(false);
    });

    let heading = match mode {
        QueueMode::Mine => "My requests",
        QueueMode::AdminQueue => "Approval queue",
    };
    let has_more = move || page.get() < total_pages.get();

    view! {
        <section class="mh-req-section mh-req-queue-section">
            // The active tab already names this view, so its heading is for
            // screen readers only.
            <h2 class="af-sr-only">{heading}</h2>

            // The status filter rides the page toolbar; the filtered total
            // opens the list.
            {move || {
                let total = total_results.get();
                (!loading.get() && total > 0).then(|| {
                    let noun = if total == 1 { "request" } else { "requests" };
                    view! { <p class="mh-req-filter-count">{format!("{total} {noun}")}</p> }
                })
            }}

            {move || match queue_state.get() {
                QueueState::Skeleton => view! { <QueueSkeleton count=5 /> }.into_any(),
                QueueState::Forbidden => {
                    let msg = error.get().map(|(_, m)| m).unwrap_or_default();
                    view! {
                        <div class="mh-req-state">
                            <Callout
                                tone="warn"
                                title="Permission required"
                                body=msg
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| ctx.navigate("/requests/mine")
                                >
                                    "Go to My requests"
                                </button>
                            </Callout>
                        </div>
                    }
                    .into_any()
                }
                QueueState::Failed => {
                    let msg = error.get().map(|(_, m)| m).unwrap_or_default();
                    view! {
                        <div class="mh-req-state">
                            <Callout
                                tone="warn"
                                title="Couldn't load requests"
                                body=msg
                            >
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| fetch_page(filter.get_untracked(), 1, false)
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Try again"</span>
                                </button>
                            </Callout>
                        </div>
                    }
                    .into_any()
                }
                QueueState::EmptyFiltered => {
                    let active_filter = filter.get();
                    view! {
                        <EmptyState
                            icon=IconName::Filter
                            title=format!("No {} requests", active_filter.label().to_ascii_lowercase())
                            hint="Try switching the status filter to All."
                        >
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| filter.set(RequestsFilter::All)
                            >
                                "Show all"
                            </button>
                        </EmptyState>
                    }
                    .into_any()
                }
                QueueState::Empty => match mode {
                    QueueMode::Mine => view! {
                        <EmptyState
                            icon=IconName::Film
                            title="No requests yet"
                            hint="Browse Discover or search for a movie or show to submit your first request."
                        >
                            <button
                                type="button"
                                class="af-v2-btn-primary"
                                on:click=move |_| ctx.navigate("/requests")
                            >
                                <Icon name=IconName::Compass class="af-icon--sm" />
                                <span>"Browse Discover"</span>
                            </button>
                        </EmptyState>
                    }
                    .into_any(),
                    QueueMode::AdminQueue => view! {
                        <EmptyState
                            icon=IconName::ShieldCheck
                            title="Approval queue is clear"
                            hint="New movie and TV requests from members will show up here."
                        />
                    }
                    .into_any(),
                },
                QueueState::Rows => view! {
                    {move || {
                        error.get().map(|(_, msg)| view! {
                            <Callout tone="warn" title="Couldn't load more requests" body=msg />
                        })
                    }}
                    <div class="mh-req-list">
                        <For
                            each=move || items.get()
                            key=|item| {
                                (
                                    item.id,
                                    item.status,
                                    item.availability,
                                    item.can_approve,
                                    item.can_decline,
                                    item.can_retry,
                                    item.can_cancel,
                                    item.can_delete,
                                    item.watch_item_id.is_some(),
                                )
                            }
                            children=move |item| {
                                let show_requester = mode != QueueMode::Mine;
                                view! {
                                    <RequestRow
                                        req=item
                                        show_requester=show_requester
                                        on_mutated=on_mutated
                                        on_reconnect_needed=on_reconnect_needed
                                    />
                                }
                            }
                        />
                    </div>
                    <Show when=has_more>
                        <div class="mh-req-load-more">
                            <button
                                type="button"
                                class="af-v2-btn"
                                disabled=move || loading_more.get()
                                on:click=move |_| {
                                    let next = page.get_untracked().saturating_add(1);
                                    fetch_page(filter.get_untracked(), next, true);
                                }
                            >
                                {move || if loading_more.get() { "Loading more…" } else { "Load more" }}
                            </button>
                        </div>
                    </Show>
                }
                .into_any(),
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::thumb_poster_url;

    #[test]
    fn queue_thumbs_request_the_154px_rendition() {
        assert_eq!(
            thumb_poster_url("/api/hub/requests/image/w342/abc.jpg"),
            "/api/hub/requests/image/w154/abc.jpg"
        );
        assert_eq!(
            thumb_poster_url("https://cdn.example.test/poster.jpg"),
            "https://cdn.example.test/poster.jpg"
        );
    }
}
