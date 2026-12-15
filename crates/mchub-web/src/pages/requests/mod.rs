//! Native McHub Requests page (`/requests` and `/seerr` compatibility alias).

mod cards;
mod connect_modal;
mod detail;
mod discover;
mod queue;
mod request_modal;

use gloo_timers::callback::Interval;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    requests_paths, DiscoverSection, MediaKind, RequestAvailability, RequestBootstrapResponse,
    RequestCapabilities, RequestMediaKind, RequestQuota, RequestQuotaBucket, RequestSeasonInfo,
    RequestServerFeatures, RequestSummary, RequestTitleDetail, RequestsFilter, SeerrStatus,
    WsServerEvent, MAX_SEARCH_QUERY_CHARS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_post_empty, copy_to_clipboard, encode_uri_component, event_within, focus_by_id,
    get_json_cancellable, ApiErr, RequestCanceler,
};
use crate::components::{Callout, Chip, Dot};
use crate::icons::{Icon, IconName};

use connect_modal::ConnectModal;
use detail::TitleDetailView;
use discover::{BrowseSectionView, DiscoverHomeView, SearchResultsView};
use queue::{QueueMode, QueueStatusSeg, RequestsQueueView};
use request_modal::RequestModal;

const SEARCH_INPUT_ID: &str = "requests-search-input";
const MORE_BTN_ID: &str = "requests-more-btn";
const SEARCH_DEBOUNCE_MS: u32 = 260;
const FALLBACK_POLL_MS: u32 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RequestsRoute {
    Discover,
    Browse(DiscoverSection),
    Search(String),
    Detail(RequestMediaKind, u64),
    Mine,
    Queue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubRouteKind {
    Discover,
    Browse,
    Search,
    Detail,
    Mine,
    Queue,
}

impl RequestsRoute {
    fn kind(&self) -> SubRouteKind {
        match self {
            Self::Discover => SubRouteKind::Discover,
            Self::Browse(_) => SubRouteKind::Browse,
            Self::Search(_) => SubRouteKind::Search,
            Self::Detail(_, _) => SubRouteKind::Detail,
            Self::Mine => SubRouteKind::Mine,
            Self::Queue => SubRouteKind::Queue,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Stage {
    Checking,
    Connected,
    SignIn(Option<String>),
    NotSetUp,
}

#[derive(Clone, Debug)]
pub(crate) struct RequestModalTarget {
    pub detail: RequestTitleDetail,
    pub initial_4k: bool,
}

pub(crate) fn is_plain_primary_click(ev: &leptos::ev::MouseEvent) -> bool {
    ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key()
}

pub(crate) fn scroll_rail_by(rail_id: &str, direction: f64) {
    let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(rail_id))
    else {
        return;
    };
    let step = ((f64::from(el.client_width()) * 0.8).max(240.0) * direction).round() as i32;
    el.set_scroll_left(el.scroll_left().saturating_add(step));
}

pub(crate) fn is_seerr_reconnect_err(err: &ApiErr) -> bool {
    err.status == 428
        || matches!(
            err.code.as_str(),
            "seerr_session_expired" | "seerr_not_connected"
        )
}

pub(crate) fn to_mchub_media_kind(kind: RequestMediaKind) -> MediaKind {
    match kind {
        RequestMediaKind::Movie => MediaKind::Movie,
        RequestMediaKind::Tv => MediaKind::Series,
    }
}

pub(crate) fn is_safe_external_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("https://") || trimmed.starts_with("http://")
}

pub(crate) fn season_is_locked(season: &RequestSeasonInfo, is_4k: bool) -> bool {
    if is_4k {
        season.requested_4k || !season.availability_4k.is_requestable()
    } else {
        season.requested || !season.availability.is_requestable()
    }
}

/// Shared eligibility check for Movie & TV Standard/4K request buttons and modal tiers.
pub(crate) fn can_request_tier(
    detail: &RequestTitleDetail,
    features: &RequestServerFeatures,
    caps: &RequestCapabilities,
    is_4k: bool,
) -> bool {
    if detail.availability == RequestAvailability::Blocklisted {
        return false;
    }
    if is_4k {
        let enabled = match detail.media_type {
            RequestMediaKind::Movie => features.movie_4k_enabled,
            RequestMediaKind::Tv => features.series_4k_enabled,
        };
        if !enabled || detail.availability_4k == RequestAvailability::Blocklisted {
            return false;
        }
    }
    if !caps.can_request(detail.media_type, is_4k) {
        return false;
    }

    let tier_avail = if is_4k {
        detail.availability_4k
    } else {
        detail.availability
    };

    match detail.media_type {
        RequestMediaKind::Movie => tier_avail.is_requestable(),
        RequestMediaKind::Tv => {
            let eligible: Vec<&RequestSeasonInfo> = detail
                .seasons
                .iter()
                .filter(|s| s.season_number > 0 || features.enable_special_episodes)
                .collect();
            if eligible.is_empty() {
                tier_avail.is_requestable()
            } else {
                eligible.iter().any(|s| !season_is_locked(s, is_4k))
            }
        }
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_value(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (percent_decode(k) == name).then(|| percent_decode(v))
    })
}

pub(crate) fn parse_requests_route(raw: &str) -> RequestsRoute {
    let without_hash = raw.split_once('#').map_or(raw, |(before, _)| before);
    let (path_part, query_part) = without_hash
        .split_once('?')
        .map_or((without_hash, ""), |(p, q)| (p, q));
    let trimmed = path_part.trim_end_matches('/');

    let sub = trimmed
        .strip_prefix("/requests")
        .or_else(|| trimmed.strip_prefix("/seerr"))
        .unwrap_or("");

    let q_param = query_value(query_part, "q");
    let tab_param = query_value(query_part, "tab");

    if sub.is_empty() {
        if let Some(q) = q_param.filter(|s| !s.trim().is_empty()) {
            return RequestsRoute::Search(q);
        }
        if let Some(tab) = tab_param.as_deref() {
            match tab.trim().to_ascii_lowercase().as_str() {
                "mine" => return RequestsRoute::Mine,
                "queue" => return RequestsRoute::Queue,
                _ => {}
            }
        }
        return RequestsRoute::Discover;
    }

    let segments: Vec<&str> = sub
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match segments.as_slice() {
        ["browse", section] => DiscoverSection::parse(section)
            .map(RequestsRoute::Browse)
            .unwrap_or(RequestsRoute::Discover),
        ["search"] => RequestsRoute::Search(q_param.unwrap_or_default()),
        ["movie", id] => id
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .map(|n| RequestsRoute::Detail(RequestMediaKind::Movie, n))
            .unwrap_or(RequestsRoute::Discover),
        ["tv", id] => id
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .map(|n| RequestsRoute::Detail(RequestMediaKind::Tv, n))
            .unwrap_or(RequestsRoute::Discover),
        ["mine"] => RequestsRoute::Mine,
        ["queue"] => RequestsRoute::Queue,
        _ => RequestsRoute::Discover,
    }
}

#[component]
fn QuotaMeterItem(label: &'static str, bucket: RequestQuotaBucket) -> impl IntoView {
    let Some(limit) = bucket.limit.filter(|&l| l > 0) else {
        return ().into_any();
    };
    let used = bucket.used.min(limit);
    let remaining = bucket
        .remaining
        .unwrap_or_else(|| limit.saturating_sub(used));
    let pct = ((f64::from(used) / f64::from(limit)) * 100.0)
        .clamp(0.0, 100.0)
        .round() as u32;
    let tone = if bucket.restricted || remaining == 0 {
        "bad"
    } else if pct >= 80 {
        "warn"
    } else {
        "accent"
    };
    let window_text = bucket.days.map(|d| format!(" · {d}d")).unwrap_or_default();
    let count_text = format!(": {used} / {limit}{window_text}");

    view! {
        <div class="mh-req-quota-item">
            <span class="mh-req-meta">
                <strong>{label}</strong>
                {count_text}
            </span>
            <div
                class="mh-req-quota-track"
                role="progressbar"
                aria-label=format!("{label} request quota")
                aria-valuenow=used.to_string()
                aria-valuemin="0"
                aria-valuemax=limit.to_string()
            >
                <div
                    class="mh-req-quota-fill"
                    data-tone=tone
                    style:width=move || format!("{pct}%")
                ></div>
            </div>
        </div>
    }
    .into_any()
}

#[component]
fn QuotaBar(quota: RequestQuota) -> impl IntoView {
    let RequestQuota { movie, tv } = quota;
    let has_movie = movie.limit.is_some_and(|l| l > 0);
    let has_tv = tv.limit.is_some_and(|l| l > 0);
    if !has_movie && !has_tv {
        return ().into_any();
    }
    view! {
        <div class="mh-req-quota-bar" aria-label="Request quotas">
            {has_movie.then(|| view! { <QuotaMeterItem label="Movies" bucket=movie /> })}
            {has_tv.then(|| view! { <QuotaMeterItem label="TV shows" bucket=tv /> })}
        </div>
    }
    .into_any()
}

#[component]
pub fn RequestsPage() -> impl IntoView {
    let ctx = crate::app();

    let initial_status = ctx.session.get_untracked().map(|s| s.seerr);
    let initial_connected = initial_status.as_ref().is_some_and(|s| s.connected);

    let bootstrap = RwSignal::new(None::<RequestBootstrapResponse>);
    let fallback_status = RwSignal::new(initial_status);
    let loading_bootstrap = RwSignal::new(true);
    let refresh_nonce = RwSignal::new(0u64);
    let connect_modal_open = RwSignal::new(false);
    let request_modal_target = RwSignal::new(None::<RequestModalTarget>);
    let more_open = RwSignal::new(false);
    let disconnecting = RwSignal::new(false);

    let initial_route = parse_requests_route(&ctx.path.get_untracked());
    let initial_search = match &initial_route {
        RequestsRoute::Search(q) => q.clone(),
        _ => String::new(),
    };
    let search_input = RwSignal::new(initial_search);
    let search_debounce_seq = RwSignal::new(0u64);
    let last_pushed_search = RwSignal::new(None::<String>);

    let bootstrap_canceler = StoredValue::new_local(RequestCanceler::new());
    on_cleanup(move || {
        let _ = bootstrap_canceler.try_with_value(RequestCanceler::abort);
    });

    let sub_route = Memo::new(move |_| parse_requests_route(&ctx.path.get()));
    let sub_route_kind = Memo::new(move |_| sub_route.get().kind());

    // The search sits in one fill-only toolbar panel on every tab, so it keeps
    // its place when the tab changes; My requests and the approval queue add
    // their status filter to its row. The mounted list owns the filter's
    // default and says when the filter has a use.
    let queue_filter = RwSignal::new(RequestsFilter::All);
    let queue_filters_shown = RwSignal::new(false);
    let toolbar_has_filter = Memo::new(move |_| {
        queue_filters_shown.get()
            && matches!(
                sub_route_kind.get(),
                SubRouteKind::Mine | SubRouteKind::Queue
            )
    });

    // Keep the search input synchronized with external URL / Back-Forward changes.
    Effect::new(move |_| match sub_route.get() {
        RequestsRoute::Search(url_q) => {
            let pushed = last_pushed_search.get_untracked();
            if pushed.as_deref() == Some(url_q.as_str()) {
                last_pushed_search.set(None);
                return;
            }
            search_debounce_seq.update(|s| *s = s.wrapping_add(1));
            if search_input.get_untracked() != url_q {
                search_input.set(url_q);
            }
        }
        _ => {
            let is_focused = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.active_element())
                .is_some_and(|el| el.id() == SEARCH_INPUT_ID);
            if !is_focused {
                search_debounce_seq.update(|s| *s = s.wrapping_add(1));
                if !search_input.get_untracked().is_empty() {
                    search_input.set(String::new());
                }
            }
        }
    });

    let sync_session_status = move |st: &SeerrStatus| {
        let already_equal = ctx
            .session
            .try_with_untracked(|opt| opt.as_ref().is_some_and(|sess| &sess.seerr == st))
            .unwrap_or(false);
        if already_equal {
            return;
        }
        let cloned = st.clone();
        ctx.session.try_update(|opt| {
            if let Some(sess) = opt {
                if sess.seerr != cloned {
                    sess.seerr = cloned;
                }
            }
        });
    };

    let fetch_bootstrap = move |show_loading: bool, bump_children: bool| {
        if show_loading {
            let _ = loading_bootstrap.try_set(true);
        }
        let Some(c) = bootstrap_canceler.try_get_value() else {
            return;
        };
        spawn_local(async move {
            let Some(res) =
                get_json_cancellable::<RequestBootstrapResponse>(requests_paths::bootstrap(), &c)
                    .await
            else {
                return;
            };
            let _ = loading_bootstrap.try_set(false);
            match res {
                Ok(resp) => {
                    sync_session_status(&resp.status);
                    let _ = fallback_status.try_set(Some(resp.status.clone()));
                    let _ = bootstrap.try_set(Some(resp));
                    if bump_children {
                        let _ = refresh_nonce.try_update(|n| *n = n.wrapping_add(1));
                    }
                }
                Err(err) => {
                    if is_seerr_reconnect_err(&err) {
                        let _ = bootstrap.try_update(|slot| {
                            if let Some(b) = slot {
                                b.status.connected = false;
                                b.status.last_error = Some(err.message.clone());
                            }
                        });
                        let _ = fallback_status.try_update(|slot| {
                            if let Some(st) = slot {
                                st.connected = false;
                                st.last_error = Some(err.message.clone());
                                sync_session_status(st);
                            }
                        });
                    }
                }
            }
        });
    };

    fetch_bootstrap(true, false);

    // Re-sync bootstrap and child views on WebSocket reconnect / 4000 resync.
    let initial_resync_epoch = ctx.resync_epoch.get_untracked();
    let last_resync_epoch = RwSignal::new(initial_resync_epoch);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync_epoch.get_untracked() {
            return;
        }
        last_resync_epoch.set(epoch);
        fetch_bootstrap(false, true);
    });

    // Live cross-device Seerr status and Requests webhook/mutation updates via WebSocket.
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
            WsServerEvent::SeerrStatusUpdated { seerr } => {
                let was_connected = bootstrap
                    .get_untracked()
                    .map(|b| b.status.connected)
                    .or_else(|| fallback_status.get_untracked().map(|s| s.connected))
                    .unwrap_or(false);
                let now_connected = seerr.connected;
                sync_session_status(&seerr);
                let _ = fallback_status.try_set(Some(seerr.clone()));
                let _ = bootstrap.try_update(|slot| {
                    if let Some(b) = slot {
                        b.status = seerr.clone();
                    }
                });
                let _ = loading_bootstrap.try_set(false);
                if !was_connected && now_connected {
                    let _ = connect_modal_open.try_set(false);
                    fetch_bootstrap(false, true);
                } else if was_connected && !now_connected {
                    let _ = request_modal_target.try_set(None);
                }
            }
            WsServerEvent::RequestsUpdated { .. } => {
                fetch_bootstrap(false, true);
            }
            _ => {}
        }
    });

    // Visibility-gated 60s fallback poll when Seerr webhooks aren't configured.
    let poll_tick = RwSignal::new(0u64);
    let poll_interval = StoredValue::new_local(Some(Interval::new(FALLBACK_POLL_MS, move || {
        let visible = web_sys::window()
            .and_then(|w| w.document())
            .is_some_and(|d| d.visibility_state() == web_sys::VisibilityState::Visible);
        if visible {
            let _ = poll_tick.try_update(|n| *n = n.wrapping_add(1));
        }
    })));
    on_cleanup(move || {
        let _ = poll_interval.try_update_value(|slot| slot.take());
    });
    Effect::new(move |_| {
        let tick = poll_tick.get();
        if tick == 0 {
            return;
        }
        let is_connected = bootstrap
            .get_untracked()
            .is_some_and(|b| b.status.connected);
        if is_connected {
            fetch_bootstrap(false, true);
        }
    });

    // Close overflow menu on Escape or outside click.
    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && more_open.try_get_untracked().unwrap_or(false) {
            more_open.set(false);
            focus_by_id(MORE_BTN_ID);
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if !ev.is_primary() || ev.button() != 0 {
            return;
        }
        if more_open.try_get_untracked().unwrap_or(false) && !event_within(&ev, ".mh-req-more") {
            more_open.set(false);
        }
    });
    on_cleanup(move || outside_handle.remove());

    let current_status = move || {
        bootstrap
            .get()
            .map(|b| b.status)
            .or_else(|| fallback_status.get())
            .or_else(|| ctx.session.get().map(|s| s.seerr))
    };
    let is_admin = move || ctx.session.get().is_some_and(|s| s.user.is_admin);

    let stage = Memo::new(move |_| {
        let st = current_status();
        if loading_bootstrap.get() && !initial_connected && bootstrap.with(Option::is_none) {
            return Stage::Checking;
        }
        match st {
            None => Stage::Checking,
            Some(s) if s.connected => Stage::Connected,
            Some(s) if s.configured => Stage::SignIn(s.last_error),
            Some(_) => Stage::NotSetUp,
        }
    });

    let status_line = move || {
        if stage.get() == Stage::Checking {
            return ("idle", "Checking connection…".to_string());
        }
        match current_status() {
            Some(s) if s.connected => ("ok", "Connected".to_string()),
            Some(s) if s.configured => ("warn", "Sign-in needed".to_string()),
            _ => ("idle", "Not set up".to_string()),
        }
    };

    // Demo mode is flagged the way the TV Guide flags its demo data: a neutral
    // chip closing the status line, after the connection state it qualifies.
    let is_demo_preview = move || current_status().is_some_and(|s| s.demo_mode && s.connected);

    let signed_in_as = move || {
        let st = current_status()?;
        if !st.connected {
            return None;
        }
        let jf_user = ctx.session.get().map(|s| s.user.username);
        st.username
            .or(st.email)
            .or(jf_user)
            .map(|u| format!("Signed in as {}", crate::api::clean_display_name(&u)))
    };

    let open_in_seerr_url = move || {
        let from_features = bootstrap.get().and_then(|b| b.features.open_in_seerr_url);
        let from_status = current_status().and_then(|s| s.public_url);
        from_features
            .or(from_status)
            .filter(|u| is_safe_external_http_url(u))
    };

    let connected = move || stage.get() == Stage::Connected;
    let can_manage_account = move || current_status().is_some_and(|s| s.connected && !s.demo_mode);
    let can_see_queue = move || {
        bootstrap.with(|b| {
            b.as_ref().is_some_and(|resp| {
                resp.capabilities.can_manage_requests || resp.capabilities.can_view_all_requests
            })
        })
    };
    let pending_queue_count = move || {
        bootstrap
            .get()
            .and_then(|b| b.counts)
            .map(|c| c.pending)
            .unwrap_or(0)
    };

    let disconnect_seerr = move || {
        if disconnecting.get_untracked() {
            return;
        }
        more_open.set(false);
        disconnecting.set(true);
        request_modal_target.set(None);
        spawn_local(async move {
            match api_post_empty::<SeerrStatus>("/api/hub/seerr/disconnect").await {
                Ok(st) => {
                    sync_session_status(&st);
                    let _ = fallback_status.try_set(Some(st.clone()));
                    let _ = bootstrap.try_update(|slot| {
                        if let Some(b) = slot {
                            b.status = st;
                        }
                    });
                    ctx.show_toast("ok", "Disconnected from Requests.");
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
            let _ = disconnecting.try_set(false);
        });
    };

    let navigate_to_search = move |raw: String| {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            last_pushed_search.set(None);
            if matches!(sub_route.get_untracked(), RequestsRoute::Search(_)) {
                ctx.navigate("/requests");
            }
            return;
        }
        last_pushed_search.set(Some(trimmed.clone()));
        let target = format!("/requests/search?q={}", encode_uri_component(&trimmed));
        if matches!(sub_route.get_untracked(), RequestsRoute::Search(_)) {
            ctx.replace_path(&target);
        } else {
            ctx.navigate(&target);
        }
    };

    let schedule_search = move |val: String| {
        let seq = search_debounce_seq.get_untracked().wrapping_add(1);
        search_debounce_seq.set(seq);
        if val.trim().is_empty() {
            navigate_to_search(String::new());
            return;
        }
        spawn_local(async move {
            TimeoutFuture::new(SEARCH_DEBOUNCE_MS).await;
            if search_debounce_seq.try_get_untracked() == Some(seq) {
                navigate_to_search(val);
            }
        });
    };

    let clear_search = move || {
        search_debounce_seq.update(|s| *s = s.wrapping_add(1));
        search_input.set(String::new());
        last_pushed_search.set(None);
        if matches!(sub_route.get_untracked(), RequestsRoute::Search(_)) {
            ctx.navigate("/requests");
        }
    };

    let on_reconnect_needed = Callback::new(move |()| {
        let _ = request_modal_target.try_set(None);
        fetch_bootstrap(false, false);
    });

    let on_mutated = Callback::new(move |()| {
        fetch_bootstrap(false, true);
    });

    let on_open_request = Callback::new(move |target: RequestModalTarget| {
        request_modal_target.set(Some(target));
    });

    let on_connected = Callback::new(move |st: SeerrStatus| {
        sync_session_status(&st);
        let _ = fallback_status.try_set(Some(st));
        fetch_bootstrap(false, true);
    });

    let on_request_success = Callback::new(move |summary: RequestSummary| {
        let tier = if summary.is_4k { " (4K)" } else { "" };
        ctx.show_toast("ok", format!("Requested “{}”{tier}.", summary.title));
        fetch_bootstrap(false, true);
    });

    let bootstrap_sig: Signal<Option<RequestBootstrapResponse>> = bootstrap.into();

    view! {
        <section
            class="af-page mh-req"
            class:mh-req--detail=move || matches!(sub_route.get(), RequestsRoute::Detail(_, _))
            data-ui="v2"
        >
            <header class="af-v2-page-head mh-req-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">"Requests"</h1>
                    <p class="af-v2-lede">"Ask for movies and TV shows, and follow them until they're ready to watch."</p>
                    <div class="mh-hero-status" role="status">
                        {move || {
                            let (tone, label) = status_line();
                            view! {
                                <Dot tone=tone />
                                // The "Signed in as" part runs inline so the
                                // separator gets plain word spacing on both sides.
                                <span>
                                    {label}
                                    {move || {
                                        signed_in_as().map(|line| {
                                            view! {
                                                <span class="mh-req-meta">{format!(" · {line}")}</span>
                                            }
                                        })
                                    }}
                                </span>
                                {move || is_demo_preview().then(|| view! {
                                    <Chip tone="neutral" xs=true class="mh-hero-status-chip">
                                        "Demo preview"
                                    </Chip>
                                })}
                            }
                        }}
                    </div>
                </div>

                <div class="mh-req-head-right">
                    <div class="mh-req-actions-bar">
                        <Show when=connected>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-page-refresh"
                                data-variant="ghost"
                                aria-label="Refresh requests"
                                title="Refresh"
                                on:click=move |_| fetch_bootstrap(false, true)
                            >
                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                <span class="af-v2-page-refresh-label">"Refresh"</span>
                            </button>
                            {move || {
                                open_in_seerr_url().map(|url| view! {
                                    <a
                                        class="af-v2-btn"
                                        data-variant="ghost"
                                        href=url
                                        target="_blank"
                                        rel="noopener noreferrer"
                                        aria-label="Open in Seerr"
                                        title="Open in Seerr"
                                    >
                                        <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                        <span>"Open in Seerr"</span>
                                    </a>
                                })
                            }}
                        </Show>
                        <Show when=can_manage_account>
                            <button
                                type="button"
                                class="af-v2-btn mh-seerr-secondary"
                                data-variant="ghost"
                                on:click=move |_| {
                                    more_open.set(false);
                                    connect_modal_open.set(true);
                                }
                            >
                                <Icon name=IconName::Link class="af-icon--sm" />
                                <span>"Switch account"</span>
                            </button>
                            <button
                                type="button"
                                class="af-v2-btn mh-seerr-secondary"
                                data-variant="ghost"
                                data-tone="bad"
                                disabled=move || disconnecting.get()
                                on:click=move |_| disconnect_seerr()
                            >
                                <Icon name=IconName::Unlink class="af-icon--sm" />
                                <span>"Disconnect"</span>
                            </button>
                            <div class="mh-req-more mh-seerr-more mh-menu-wrap">
                                <button
                                    id=MORE_BTN_ID
                                    type="button"
                                    class="af-v2-icon-btn"
                                    data-variant="ghost"
                                    aria-label="Account actions"
                                    aria-haspopup="menu"
                                    aria-expanded=move || more_open.get().to_string()
                                    on:click=move |_| more_open.update(|v| *v = !*v)
                                >
                                    <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
                                </button>
                                <Show when=move || more_open.get()>
                                    <div class="mh-menu" role="menu" aria-label="Account actions">
                                        <button
                                            type="button"
                                            class="mh-menu-item"
                                            role="menuitem"
                                            on:click=move |_| {
                                                more_open.set(false);
                                                connect_modal_open.set(true);
                                            }
                                        >
                                            <Icon name=IconName::Link class="af-icon--sm" />
                                            <span>"Switch account"</span>
                                        </button>
                                        <button
                                            type="button"
                                            class="mh-menu-item"
                                            role="menuitem"
                                            data-tone="bad"
                                            disabled=move || disconnecting.get()
                                            on:click=move |_| disconnect_seerr()
                                        >
                                            <Icon name=IconName::Unlink class="af-icon--sm" />
                                            <span>"Disconnect"</span>
                                        </button>
                                    </div>
                                </Show>
                            </div>
                        </Show>
                    </div>
                </div>
            </header>

            {move || match stage.get() {
                Stage::Checking => view! {
                    <div class="mh-req-state">
                        <div class="mh-seerr-wait" role="status">
                            <span class="mh-spinner" aria-hidden="true"></span>
                            <span>"Checking connection…"</span>
                        </div>
                    </div>
                }
                .into_any(),
                Stage::SignIn(last_error) => {
                    let tone = if last_error.is_some() { "warn" } else { "accent" };
                    let body = last_error.unwrap_or_else(|| {
                        "Sign in once with your media account. Your session stays connected here so you won't have to sign in again.".to_string()
                    });
                    view! {
                        <div class="mh-req-state">
                            <Callout
                                tone=tone
                                title="Sign in to request movies & shows"
                                body=body
                            >
                                <button
                                    type="button"
                                    class=move || {
                                        if connect_modal_open.get() {
                                            "af-v2-btn"
                                        } else {
                                            "af-v2-btn-primary"
                                        }
                                    }
                                    on:click=move |_| connect_modal_open.set(true)
                                >
                                    <Icon name=IconName::Link class="af-icon--sm" />
                                    <span>"Sign in to request movies & shows"</span>
                                </button>
                            </Callout>
                        </div>
                    }
                    .into_any()
                }
                Stage::NotSetUp => {
                    if is_admin() {
                        const SEERR_ENV_EXAMPLE: &str = "JELLYSEERR_URL=http://localhost:5055";
                        view! {
                            <div class="mh-req-state">
                                <Callout
                                    tone="accent"
                                    title="Requests aren't set up yet"
                                    body="Point McHub at your Seerr address in the server environment, then restart McHub to enable movie and show requests here."
                                >
                                    <code class="mh-req-setup-snippet">{SEERR_ENV_EXAMPLE}</code>
                                    <div class="mh-req-setup-actions">
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| {
                                                spawn_local(async move {
                                                    if copy_to_clipboard(SEERR_ENV_EXAMPLE).await {
                                                        ctx.show_toast("ok", "Copied config example.");
                                                    } else {
                                                        ctx.show_toast("bad", "Could not copy config example.");
                                                    }
                                                });
                                            }
                                        >
                                            <Icon name=IconName::Copy class="af-icon--sm" />
                                            <span>"Copy config example"</span>
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            on:click=move |_| {
                                                if let Some(el) = web_sys::window()
                                                    .and_then(|w| w.document())
                                                    .and_then(|d| d.get_element_by_id("header-admin-ops-btn"))
                                                    .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
                                                {
                                                    el.click();
                                                }
                                            }
                                        >
                                            <Icon name=IconName::Activity class="af-icon--sm" />
                                            <span>"Open Server Operations"</span>
                                        </button>
                                    </div>
                                </Callout>
                            </div>
                        }
                        .into_any()
                    } else {
                        view! {
                            <div class="mh-req-state">
                                <Callout
                                    tone="accent"
                                    title="Requests aren't available yet"
                                    body="Movie and show requests aren't enabled yet. Ask your host to turn them on."
                                />
                            </div>
                        }
                        .into_any()
                    }
                }
                Stage::Connected => view! {
                    <div class="mh-req-subnav">
                        <nav class="mh-req-tabs" aria-label="Requests navigation">
                            <a
                                class=move || {
                                    if matches!(
                                        sub_route.get(),
                                        RequestsRoute::Discover
                                            | RequestsRoute::Browse(_)
                                            | RequestsRoute::Search(_)
                                            | RequestsRoute::Detail(_, _)
                                    ) {
                                        "mh-req-tab mh-req-tab--active"
                                    } else {
                                        "mh-req-tab"
                                    }
                                }
                                href="/requests"
                                aria-current=move || {
                                    matches!(sub_route.get(), RequestsRoute::Discover)
                                        .then_some("page")
                                }
                                on:click=move |ev| {
                                    if is_plain_primary_click(&ev) {
                                        ev.prevent_default();
                                        ctx.navigate("/requests");
                                    }
                                }
                            >
                                <Icon name=IconName::Compass class="af-icon--sm" />
                                <span>"Discover"</span>
                            </a>
                            <a
                                class="mh-req-tab"
                                href="/requests/mine"
                                aria-current=move || {
                                    matches!(sub_route.get(), RequestsRoute::Mine).then_some("page")
                                }
                                on:click=move |ev| {
                                    if is_plain_primary_click(&ev) {
                                        ev.prevent_default();
                                        ctx.navigate("/requests/mine");
                                    }
                                }
                            >
                                <Icon name=IconName::ListOrdered class="af-icon--sm" />
                                <span>"My requests"</span>
                            </a>
                            <Show when=can_see_queue>
                                <a
                                    class="mh-req-tab"
                                    href="/requests/queue"
                                    aria-current=move || {
                                        matches!(sub_route.get(), RequestsRoute::Queue)
                                            .then_some("page")
                                    }
                                    on:click=move |ev| {
                                        if is_plain_primary_click(&ev) {
                                            ev.prevent_default();
                                            ctx.navigate("/requests/queue");
                                        }
                                    }
                                >
                                    <Icon name=IconName::ShieldCheck class="af-icon--sm" />
                                    <span>"Approval queue"</span>
                                    {move || {
                                        let pending = pending_queue_count();
                                        (pending > 0).then(|| view! {
                                            <span class="mh-req-tab-badge" data-tone="warn">{pending}</span>
                                        })
                                    }}
                                </a>
                            </Show>
                        </nav>

                        <div class="mh-req-toolbar af-v2-panel af-v2-panel--toolbar">
                        <div class="mh-req-search-wrap" role="search">
                            <Icon name=IconName::Search class="af-icon af-v2-search-icon" />
                            <input
                                id=SEARCH_INPUT_ID
                                type="search"
                                class="mh-req-search-input"
                                placeholder="Search movies & TV shows…"
                                aria-label="Search movies and TV shows to request"
                                autocomplete="off"
                                maxlength=MAX_SEARCH_QUERY_CHARS as i64
                                prop:value=move || search_input.get()
                                on:input=move |ev| {
                                    let val = event_target_value(&ev);
                                    search_input.set(val.clone());
                                    schedule_search(val);
                                }
                                on:keydown=move |ev: web_sys::KeyboardEvent| {
                                    if ev.key() == "Enter" {
                                        ev.prevent_default();
                                        search_debounce_seq.update(|s| *s = s.wrapping_add(1));
                                        navigate_to_search(search_input.get_untracked());
                                    } else if ev.key() == "Escape"
                                        && !search_input.get_untracked().is_empty()
                                    {
                                        ev.prevent_default();
                                        clear_search();
                                    }
                                }
                            />
                            {move || {
                                if !search_input.get().is_empty() {
                                    view! {
                                        <button
                                            type="button"
                                            class="mh-req-search-clear"
                                            aria-label="Clear search"
                                            title="Clear search"
                                            on:click=move |_| clear_search()
                                        >
                                            <Icon name=IconName::X class="af-icon--sm" />
                                        </button>
                                    }
                                    .into_any()
                                } else {
                                    // No "/" hint chip, as on Home: only the top bar's palette
                                    // trigger advertises a key.
                                    ().into_any()
                                }
                            }}
                        </div>
                        <Show when=move || toolbar_has_filter.get()>
                            <QueueStatusSeg filter=queue_filter />
                        </Show>
                        </div>
                    </div>

                    {move || {
                        (sub_route_kind.get() != SubRouteKind::Detail)
                            .then(|| bootstrap.get().and_then(|b| b.quota))
                            .flatten()
                            .map(|quota| view! { <QuotaBar quota=quota /> })
                    }}

                    <div class="mh-req-body">
                        {move || match sub_route_kind.get() {
                            SubRouteKind::Discover => view! {
                                <DiscoverHomeView
                                    refresh_nonce=refresh_nonce
                                    on_reconnect_needed=on_reconnect_needed
                                />
                            }
                            .into_any(),
                            SubRouteKind::Browse => {
                                let initial_sec = match sub_route.get_untracked() {
                                    RequestsRoute::Browse(s) => s,
                                    _ => DiscoverSection::Trending,
                                };
                                let section_sig = Signal::derive(move || match sub_route.get() {
                                    RequestsRoute::Browse(s) => s,
                                    _ => initial_sec,
                                });
                                view! {
                                    <BrowseSectionView
                                        section=section_sig
                                        refresh_nonce=refresh_nonce
                                        on_reconnect_needed=on_reconnect_needed
                                    />
                                }
                                .into_any()
                            }
                            SubRouteKind::Search => {
                                let query_sig = Signal::derive(move || match sub_route.get() {
                                    RequestsRoute::Search(cur) => cur,
                                    _ => String::new(),
                                });
                                view! {
                                    <SearchResultsView
                                        query=query_sig
                                        refresh_nonce=refresh_nonce
                                        on_reconnect_needed=on_reconnect_needed
                                    />
                                }
                                .into_any()
                            }
                            SubRouteKind::Detail => {
                                let (initial_kind, initial_id) = match sub_route.get_untracked() {
                                    RequestsRoute::Detail(k, i) => (k, i),
                                    _ => (RequestMediaKind::Movie, 0),
                                };
                                let kind_sig = Signal::derive(move || match sub_route.get() {
                                    RequestsRoute::Detail(k, _) => k,
                                    _ => initial_kind,
                                });
                                let id_sig = Signal::derive(move || match sub_route.get() {
                                    RequestsRoute::Detail(_, i) => i,
                                    _ => initial_id,
                                });
                                view! {
                                    <TitleDetailView
                                        media_type=kind_sig
                                        tmdb_id=id_sig
                                        bootstrap=bootstrap_sig
                                        refresh_nonce=refresh_nonce
                                        on_open_request=on_open_request
                                        on_mutated=on_mutated
                                        on_reconnect_needed=on_reconnect_needed
                                    />
                                }
                                .into_any()
                            }
                            SubRouteKind::Mine => view! {
                                <RequestsQueueView
                                    mode=QueueMode::Mine
                                    filter=queue_filter
                                    filters_shown=queue_filters_shown
                                    refresh_nonce=refresh_nonce
                                    on_mutated=on_mutated
                                    on_reconnect_needed=on_reconnect_needed
                                />
                            }
                            .into_any(),
                            SubRouteKind::Queue => {
                                let queue_access = Memo::new(move |_| {
                                    bootstrap.with(|b| {
                                        b.as_ref().map(|resp| {
                                            resp.capabilities.can_manage_requests
                                                || resp.capabilities.can_view_all_requests
                                        })
                                    })
                                });
                                view! {
                                    {move || match queue_access.get() {
                                        None => view! { <cards::QueueSkeleton count=5 /> }.into_any(),
                                        Some(true) => view! {
                                            <RequestsQueueView
                                                mode=QueueMode::AdminQueue
                                                filter=queue_filter
                                                filters_shown=queue_filters_shown
                                                refresh_nonce=refresh_nonce
                                                on_mutated=on_mutated
                                                on_reconnect_needed=on_reconnect_needed
                                            />
                                        }
                                        .into_any(),
                                        Some(false) => view! {
                                            <div class="mh-req-state">
                                                <Callout
                                                    tone="warn"
                                                    title="Permission required"
                                                    body="You need request management permission to view the approval queue."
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
                                        .into_any(),
                                    }}
                                }
                                .into_any()
                            }
                        }}
                    </div>
                }
                .into_any(),
            }}

            <ConnectModal open=connect_modal_open on_connected=on_connected />
            <RequestModal
                target=request_modal_target
                bootstrap=bootstrap_sig
                on_success=on_request_success
                on_reconnect_needed=on_reconnect_needed
            />
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_requests_and_seerr_subroutes() {
        assert_eq!(parse_requests_route("/requests"), RequestsRoute::Discover);
        assert_eq!(parse_requests_route("/seerr/"), RequestsRoute::Discover);
        assert_eq!(
            parse_requests_route("/requests?q=Dune%20Part%20Two"),
            RequestsRoute::Search("Dune Part Two".to_string())
        );
        assert_eq!(parse_requests_route("/seerr?tab=mine"), RequestsRoute::Mine);
        assert_eq!(
            parse_requests_route("/requests?tab=queue"),
            RequestsRoute::Queue
        );
        assert_eq!(
            parse_requests_route("/requests/browse/popular_movies"),
            RequestsRoute::Browse(DiscoverSection::PopularMovies)
        );
        assert_eq!(
            parse_requests_route("/seerr/browse/upcoming_tv"),
            RequestsRoute::Browse(DiscoverSection::UpcomingTv)
        );
        assert_eq!(
            parse_requests_route("/requests/search?q=Severance"),
            RequestsRoute::Search("Severance".to_string())
        );
        assert_eq!(
            parse_requests_route("/requests/movie/693134"),
            RequestsRoute::Detail(RequestMediaKind::Movie, 693134)
        );
        assert_eq!(
            parse_requests_route("/seerr/tv/95396"),
            RequestsRoute::Detail(RequestMediaKind::Tv, 95396)
        );
        assert_eq!(parse_requests_route("/requests/mine"), RequestsRoute::Mine);
        assert_eq!(parse_requests_route("/seerr/queue"), RequestsRoute::Queue);
        assert_eq!(
            parse_requests_route("/requests/movie/0"),
            RequestsRoute::Discover
        );
    }

    #[test]
    fn tier_eligibility_respects_permissions_4k_and_partial_seasons() {
        let mut detail = RequestTitleDetail {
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
            watch_item_id: Some("demo-show-severance".to_string()),
            trailer_url: None,
            number_of_seasons: Some(2),
            number_of_episodes: Some(19),
            seasons: vec![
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
                    availability_4k: RequestAvailability::Unknown,
                    requested: false,
                    requested_4k: false,
                },
            ],
            cast: Vec::new(),
            requests: Vec::new(),
        };
        let features = RequestServerFeatures {
            version: Some("3.0.0".to_string()),
            movie_4k_enabled: true,
            series_4k_enabled: true,
            partial_requests_enabled: true,
            enable_special_episodes: false,
            open_in_seerr_url: None,
        };
        let caps = RequestCapabilities {
            can_request_tv: true,
            can_request_4k_tv: true,
            ..Default::default()
        };

        assert!(can_request_tier(&detail, &features, &caps, false));
        assert!(can_request_tier(&detail, &features, &caps, true));

        // Locking Season 2 disables Standard requests while 4K remains open.
        detail.seasons[1].requested = true;
        assert!(!can_request_tier(&detail, &features, &caps, false));
        assert!(can_request_tier(&detail, &features, &caps, true));

        // Blocklisting disables both tiers.
        detail.availability = RequestAvailability::Blocklisted;
        assert!(!can_request_tier(&detail, &features, &caps, false));
        assert!(!can_request_tier(&detail, &features, &caps, true));
    }
}
