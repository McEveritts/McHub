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

/// Clear, labeled card actions so every viewer immediately knows what each button does.
#[component]
fn CardActions(item: MediaItem) -> impl IntoView {
    let ctx = crate::app();
    let jf_url = item.jellyfin_url.clone();
    let item_for_discuss = item.clone();
    let item_for_issue = item.clone();
    let title = item.title.clone();
    let watch_aria = format!("Watch {title}");
    let chat_aria = format!("Chat about {title}");
    let issue_aria = format!("Report a problem with {title}");

    view! {
        <div class="mh-media-actions">
            {jf_url.map(|url| {
                view! {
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
        </div>
    }
}

#[component]
fn MediaCard(item: MediaItem, #[prop(optional)] wide: bool) -> impl IntoView {
    let meta = format_item_meta(&item);
    let pct = item.played_percentage.map(|p| p.clamp(0.0, 100.0));
    let rating = item.community_rating.filter(|r| *r > 0.0);
    let title = item.title.clone();
    let title_attr = title.clone();

    // Wide (continue watching) cards always show progress; poster cards reveal
    // the community rating on hover / focus only.
    let overlay = match (wide, pct, rating) {
        (true, Some(p), _) => Some(
            view! {
                <span class="mh-poster-tag">{format!("{p:.0}%")}</span>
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
            }
            .into_any(),
        ),
        (false, _, Some(r)) => Some(
            view! {
                <span class="mh-poster-tag mh-poster-tag--hover">
                    <Icon name=IconName::Star class="af-icon--sm" />
                    {format!("{r:.1}")}
                </span>
            }
            .into_any(),
        ),
        _ => None,
    };

    let card_cls = if wide {
        "mh-media-card mh-media-card--wide"
    } else {
        "mh-media-card"
    };

    view! {
        <article class=card_cls>
            {match overlay {
                Some(ov) => view! { <PosterThumb item=item.clone() wide=wide>{ov}</PosterThumb> }
                    .into_any(),
                None => view! { <PosterThumb item=item.clone() wide=wide /> }.into_any(),
            }}
            <div class="mh-media-body">
                <h3 class="mh-media-title" title=title_attr>{title}</h3>
                <p class="mh-media-meta">{meta}</p>
            </div>
            <CardActions item=item />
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
            <CardActions item=item />
        </article>
    }
}

#[component]
fn UpcomingDropCard(drop_item: UpcomingDrop) -> impl IntoView {
    let icon = match drop_item.kind {
        MediaKind::Movie => IconName::Film,
        _ => IconName::Tv,
    };
    let when_label = fmt_upcoming_date(&drop_item.release_date);
    let title = drop_item.title.clone();
    let title_attr = title.clone();
    let status_chip = if drop_item.available {
        ("ok", "Ready to watch")
    } else if drop_item.monitored {
        ("accent", "Auto-adding")
    } else {
        ("idle", "Coming soon")
    };

    view! {
        <article class="af-v2-card mh-upcoming-card">
            <div class="mh-upcoming-head">
                <span class="mh-upcoming-when">
                    <Icon name=icon class="af-icon--sm" />
                    <span>{when_label}</span>
                </span>
                <Chip tone=status_chip.0 xs=true>{status_chip.1}</Chip>
            </div>
            <h3 class="mh-upcoming-title" title=title_attr>{title}</h3>
            {drop_item.detail.map(|d| view! { <p class="mh-upcoming-detail">{d}</p> })}
        </article>
    }
}

/// Poster-shaped skeleton shelf used while the library loads.
#[component]
fn ShelfSkeleton(#[prop(optional)] wide: bool, count: usize) -> impl IntoView {
    let grid = if wide {
        "mh-media-grid mh-media-grid--wide"
    } else {
        "mh-media-grid"
    };
    let shape = if wide {
        "af-v2-skeleton mh-skeleton-card mh-skeleton-card--wide"
    } else {
        "af-v2-skeleton mh-skeleton-card"
    };
    view! {
        <div class=grid aria-hidden="true">
            {(0..count).map(|_| view! { <div class=shape></div> }).collect_view()}
        </div>
    }
}

/// Section heading with an inline quiet tabular count and optional link action.
#[component]
fn ShelfHead(
    #[prop(into)] title: String,
    count: usize,
    #[prop(optional, into)] link_label: String,
    #[prop(optional)] link_icon: Option<IconName>,
    #[prop(optional)] on_link: Option<Callback<()>>,
) -> impl IntoView {
    view! {
        <div class="af-v2-section-head">
            <h2 class="af-v2-section-title">
                {title}
                <span class="af-v2-section-count">{count}</span>
            </h2>
            {on_link.map(|cb| {
                view! {
                    <button
                        type="button"
                        class="af-v2-section-link"
                        on:click=move |_| cb.run(())
                    >
                        {link_icon.map(|i| view! { <Icon name=i class="af-icon--sm" /> })}
                        <span>{link_label.clone()}</span>
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </button>
                }
            })}
        </div>
    }
}

#[component]
pub fn HomePage() -> impl IntoView {
    let ctx = crate::app();

    let initial_ws = ctx.workspace_state.get_untracked();
    let home_data = RwSignal::new(None::<MediaHomeResponse>);
    let loading = RwSignal::new(true);
    let load_error = RwSignal::new(None::<String>);
    let home_seq = RwSignal::new(0u64);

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
            let res = api_get::<MediaHomeResponse>("/api/hub/media/home").await;
            if home_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match res {
                Ok(data) => {
                    let active_issues =
                        (data.counts.open_issues + data.counts.investigating_issues) as i64;
                    let _ = ctx.open_issues_count.try_set(active_issues);
                    let _ = home_data.try_set(Some(data));
                    let _ = loading.try_set(false);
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
            } => {
                if origin_device_id != ctx.local_device_id()
                    && ctx.follow_live_devices.get_untracked()
                {
                    let cur_q = search_query.get_untracked();
                    let cur_k = search_kind.get_untracked();
                    if state.home_search_query != cur_q || state.home_search_kind != cur_k {
                        search_query.set(state.home_search_query.clone());
                        search_kind.set(state.home_search_kind.clone());
                        trigger_search(state.home_search_query, state.home_search_kind);
                    }
                }
            }
            WsServerEvent::SyncSnapshot { snapshot } => {
                if search_query.get_untracked().trim().is_empty()
                    && !snapshot.state.home_search_query.trim().is_empty()
                {
                    search_query.set(snapshot.state.home_search_query.clone());
                    search_kind.set(snapshot.state.home_search_kind.clone());
                    trigger_search(
                        snapshot.state.home_search_query,
                        snapshot.state.home_search_kind,
                    );
                }
            }
            WsServerEvent::MessageCreated { message } => {
                if message.parent_id.is_none() {
                    home_data.try_update(|opt| {
                        if let Some(d) = opt {
                            d.counts.total_messages = d.counts.total_messages.saturating_add(1);
                        }
                    });
                }
            }
            WsServerEvent::MessageDeleted {
                parent_id: None, ..
            } => {
                home_data.try_update(|opt| {
                    if let Some(d) = opt {
                        d.counts.total_messages = d.counts.total_messages.saturating_sub(1);
                    }
                });
            }
            WsServerEvent::IssueCreated { counts, .. }
            | WsServerEvent::IssueUpdated { counts, .. }
            | WsServerEvent::IssueDeleted { counts, .. }
            | WsServerEvent::IssueMerged { counts, .. } => {
                let active = (counts.open + counts.investigating).max(0);
                let _ = ctx.open_issues_count.try_set(active);
                home_data.try_update(|opt| {
                    if let Some(d) = opt {
                        d.counts.open_issues = counts.open.max(0) as u64;
                        d.counts.investigating_issues = counts.investigating.max(0) as u64;
                        d.counts.resolved_issues = counts.resolved.max(0) as u64;
                    }
                });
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

    let chat_val = Signal::derive(move || {
        home_data
            .get()
            .map(|d| d.counts.total_messages.to_string())
            .unwrap_or_else(|| "0".to_string())
    });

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
            "Tap to join show talk".to_string()
        } else {
            format!("{online} people online")
        }
    });

    let chat_tone = Signal::derive(|| "accent".to_string());

    let issues_val = Signal::derive(move || {
        home_data
            .get()
            .map(|d| (d.counts.open_issues + d.counts.investigating_issues).to_string())
            .unwrap_or_else(|| ctx.open_issues_count.get().max(0).to_string())
    });

    let issues_meta = Signal::derive(|| "Report buffering or subtitle issues".to_string());

    let issues_tone = Signal::derive(move || {
        let active = home_data
            .get()
            .map(|d| d.counts.open_issues + d.counts.investigating_issues)
            .unwrap_or_else(|| ctx.open_issues_count.get().max(0) as u64);
        if active > 0 {
            "warn".to_string()
        } else {
            "ok".to_string()
        }
    });

    let kind_filters: [(&'static str, &'static str); 4] = [
        ("", "All"),
        (MediaKind::Series.as_str(), "TV"),
        (MediaKind::Movie.as_str(), "Movies"),
        (MediaKind::LiveTv.as_str(), "Live TV"),
    ];

    let go_seerr = Callback::new(move |_| ctx.navigate("/seerr"));
    let go_discuss = Callback::new(move |_| ctx.navigate("/discuss"));
    let go_issues = Callback::new(move |_| ctx.navigate("/issues"));
    let go_live = Callback::new(move |_| ctx.navigate("/discuss?channel=live-tv"));

    let clear_search = move || {
        let kind = search_kind.get_untracked();
        search_query.set(String::new());
        trigger_search(String::new(), kind.clone());
        push_search_workspace(String::new(), kind);
    };

    view! {
        <section class="af-page mh-home" data-ui="v2">
            <header class="af-v2-page-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">
                        {move || format!("Welcome back, {}", display_name())}
                    </h1>
                    <p class="af-v2-lede">
                        "Pick up your shows, search the library, or ask for something new."
                    </p>
                </div>
                <div class="af-v2-page-actions">
                    <button
                        type="button"
                        class="af-v2-btn"
                        data-variant="ghost"
                        disabled=move || loading.get()
                        on:click=move |_| fetch_home()
                    >
                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        <span>"Refresh"</span>
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn-primary"
                        on:click=move |_| ctx.navigate("/issues?new=1")
                    >
                        <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                        <span>"Report a problem"</span>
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
                                    class="af-v2-btn-primary af-v2-btn-primary--sm"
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
                                        ctx.continuity_resume.set(None);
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
                            placeholder="Search movies, shows, or channels"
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
                            (!search_query.get().is_empty()).then(|| {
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
                            })
                        }}
                    </div>
                    <div class="af-v2-seg" role="group" aria-label="Filter library search">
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
                    let body = if search_loading.get() {
                        view! { <ShelfSkeleton count=6 /> }.into_any()
                    } else if let Some(err) = search_error.get() {
                        view! { <Callout tone="warn" title="Search error" body=err /> }.into_any()
                    } else {
                        let items = search_results.get();
                        if items.is_empty() {
                            view! {
                                <EmptyState
                                    icon=IconName::Search
                                    title="No matching titles"
                                    hint="Try another title or filter, or ask for it in Requests."
                                >
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-tone="accent"
                                        on:click=move |_| ctx.navigate("/seerr")
                                    >
                                        "Request a title"
                                    </button>
                                </EmptyState>
                            }
                            .into_any()
                        } else {
                            view! {
                                <div class="mh-media-grid">
                                    {items
                                        .into_iter()
                                        .map(|item| view! { <MediaCard item=item /> })
                                        .collect_view()}
                                </div>
                            }
                            .into_any()
                        }
                    };
                    let count = if search_loading.get() { 0 } else { search_results.with(Vec::len) };
                    view! {
                        <section class="af-v2-section mh-search-results" aria-live="polite">
                            <ShelfHead title=format!("Results for “{}”", q.trim()) count=count />
                            {body}
                        </section>
                    }
                    .into_any()
                }}
            </div>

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

                let cw_count = data.continue_watching.len();
                let upcoming_count = data.upcoming_drops.len();
                let movies_count = data.recent_movies.len();
                let shows_count = data.recent_shows.len();
                let live_count = data.live_channels.len();

                view! {
                    <>
                        <section class="af-v2-section">
                            <ShelfHead title="Continue watching" count=cw_count />
                            {if data.continue_watching.is_empty() {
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
                                    <div class="mh-media-grid mh-media-grid--wide">
                                        {data
                                            .continue_watching
                                            .into_iter()
                                            .map(|item| view! { <MediaCard item=item wide=true /> })
                                            .collect_view()}
                                    </div>
                                }
                                .into_any()
                            }}
                        </section>

                        <section class="af-v2-section">
                            <ShelfHead
                                title="Recently added movies"
                                count=movies_count
                                link_label="Request a title"
                                link_icon=IconName::Compass
                                on_link=go_seerr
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
                                    <div class="mh-media-grid">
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

                        <section class="af-v2-section">
                            <ShelfHead title="Recently added TV shows" count=shows_count />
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
                                    <div class="mh-media-grid">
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

                        <section class="af-v2-section">
                            <ShelfHead
                                title="Live TV"
                                count=live_count
                                link_label="Live TV chat"
                                link_icon=IconName::MessageSquare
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
                                    <div class="mh-live-grid">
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

                        {(!data.upcoming_drops.is_empty()).then(|| {
                            view! {
                                <section class="af-v2-section">
                                    <ShelfHead
                                        title="Coming soon"
                                        count=upcoming_count
                                        link_label="Request a title"
                                        link_icon=IconName::Compass
                                        on_link=go_seerr
                                    />
                                    <div class="mh-upcoming-strip">
                                        {data
                                            .upcoming_drops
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
                        meta=chat_meta
                        tone=chat_tone
                        on_click=go_discuss
                    />
                    <KpiTile
                        label="Help & Fixes"
                        value=issues_val
                        meta=issues_meta
                        tone=issues_tone
                        on_click=go_issues
                    />
                </div>
            </section>
        </section>
    }
}
