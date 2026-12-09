use gloo_events::EventListener;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    AdminAuditEntry, AdminLivePulseResponse, AlertTestResponse, BackupFileInfo,
    BackupStatusResponse, CreateMuteRequest, OpsStatusResponse, PlayMethodKind,
    UsageInsightsResponse, UserMute, UserSummary, MAX_MUTE_REASON_CHARS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_post, api_post_empty, clean_display_name, fmt_date_time,
    fmt_relative_time, humanize_transcode_reason,
};
use crate::components::{Callout, Chip, EmptyState, KpiTile};
use crate::icons::{Icon, IconName};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpsTab {
    Pulse,
    Insights,
    Moderation,
    Backups,
}

#[component]
pub fn AdminOpsDrawer(open: RwSignal<bool>) -> impl IntoView {
    let ctx = crate::app();
    let active_tab = RwSignal::new(OpsTab::Pulse);
    let backdrop_pressed = StoredValue::new(false);

    // Live Pulse state
    let pulse_data = RwSignal::new(None::<AdminLivePulseResponse>);
    let pulse_loading = RwSignal::new(false);
    let pulse_error = RwSignal::new(None::<String>);
    let pulse_gen = RwSignal::new(0u64);

    // Usage Insights state
    let insights_days = RwSignal::new(30i64);
    let insights_data = RwSignal::new(None::<UsageInsightsResponse>);
    let insights_loading = RwSignal::new(false);
    let insights_error = RwSignal::new(None::<String>);

    // Moderation & Audit state
    let users_list = RwSignal::new(Vec::<UserSummary>::new());
    let mutes_list = RwSignal::new(Vec::<UserMute>::new());
    let audit_list = RwSignal::new(Vec::<AdminAuditEntry>::new());
    let mod_loading = RwSignal::new(false);
    let mod_error = RwSignal::new(None::<String>);
    let mute_user_id = RwSignal::new(String::new());
    let mute_minutes = RwSignal::new(60i64);
    let mute_reason = RwSignal::new(String::new());
    let mute_saving = RwSignal::new(false);

    // Backups & Alerts state
    let backups_data = RwSignal::new(None::<BackupStatusResponse>);
    let ops_status = RwSignal::new(None::<OpsStatusResponse>);
    let ops_loading = RwSignal::new(false);
    let ops_error = RwSignal::new(None::<String>);
    let backup_running = RwSignal::new(false);
    let alert_testing = RwSignal::new(false);
    let alert_test_result = RwSignal::new(None::<AlertTestResponse>);

    let load_pulse = move |silent: bool| {
        if !silent {
            pulse_loading.try_set(true);
        }
        pulse_error.try_set(None);
        spawn_local(async move {
            let res = api_get::<AdminLivePulseResponse>("/api/hub/admin/pulse").await;
            let _ = pulse_loading.try_set(false);
            match res {
                Ok(data) => {
                    pulse_data.try_set(Some(data));
                }
                Err(err) => {
                    if !silent {
                        pulse_error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    let load_insights = move |days: i64| {
        insights_loading.try_set(true);
        insights_error.try_set(None);
        spawn_local(async move {
            let url = format!("/api/hub/admin/insights?days={days}");
            let res = api_get::<UsageInsightsResponse>(&url).await;
            let _ = insights_loading.try_set(false);
            match res {
                Ok(data) => {
                    insights_data.try_set(Some(data));
                }
                Err(err) => {
                    insights_error.try_set(Some(err.message));
                }
            }
        });
    };

    let load_moderation = move || {
        mod_loading.try_set(true);
        mod_error.try_set(None);
        spawn_local(async move {
            let (u_res, m_res, a_res) = futures::join!(
                api_get::<Vec<UserSummary>>("/api/hub/admin/users"),
                api_get::<Vec<UserMute>>("/api/hub/admin/mutes"),
                api_get::<Vec<AdminAuditEntry>>("/api/hub/admin/audit?limit=40"),
            );
            let _ = mod_loading.try_set(false);
            match u_res {
                Ok(list) => {
                    let first_target = list
                        .iter()
                        .find(|u| !u.is_admin)
                        .map(|u| u.id.clone())
                        .unwrap_or_default();
                    if mute_user_id
                        .try_get_untracked()
                        .is_some_and(|v| v.is_empty())
                        && !first_target.is_empty()
                    {
                        mute_user_id.try_set(first_target);
                    }
                    users_list.try_set(list);
                }
                Err(err) => {
                    mod_error.try_set(Some(err.message));
                }
            }
            if let Ok(mutes) = m_res {
                mutes_list.try_set(mutes);
            }
            if let Ok(audit) = a_res {
                audit_list.try_set(audit);
            }
        });
    };

    let load_backups_and_ops = move || {
        ops_loading.try_set(true);
        ops_error.try_set(None);
        spawn_local(async move {
            let (b_res, o_res) = futures::join!(
                api_get::<BackupStatusResponse>("/api/hub/admin/backups"),
                api_get::<OpsStatusResponse>("/api/hub/admin/ops-status"),
            );
            let _ = ops_loading.try_set(false);
            match b_res {
                Ok(b) => {
                    backups_data.try_set(Some(b));
                }
                Err(err) => {
                    ops_error.try_set(Some(err.message));
                }
            }
            if let Ok(o) = o_res {
                ops_status.try_set(Some(o));
            }
        });
    };

    // Fetch active tab & run 10s Live Pulse polling only while open on Pulse tab.
    Effect::new(move |_| {
        let is_open = open.get();
        let tab = active_tab.get();
        let gen = pulse_gen.get_untracked().wrapping_add(1);
        pulse_gen.set(gen);

        if !is_open {
            return;
        }
        match tab {
            OpsTab::Pulse => {
                load_pulse(false);
                spawn_local(async move {
                    loop {
                        TimeoutFuture::new(10_000).await;
                        if pulse_gen.try_get_untracked() != Some(gen)
                            || !open.try_get_untracked().unwrap_or(false)
                            || active_tab.try_get_untracked() != Some(OpsTab::Pulse)
                        {
                            break;
                        }
                        load_pulse(true);
                    }
                });
            }
            OpsTab::Insights => {
                load_insights(insights_days.get_untracked());
            }
            OpsTab::Moderation => {
                load_moderation();
            }
            OpsTab::Backups => {
                load_backups_and_ops();
            }
        }
    });

    // Global Escape close while Ops drawer is open.
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        let listener = EventListener::new(&doc, "keydown", move |ev| {
            let Some(ke) = ev.dyn_ref::<web_sys::KeyboardEvent>() else {
                return;
            };
            if ke.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
                ke.prevent_default();
                open.try_set(false);
            }
        });
        let listener_holder = StoredValue::new_local(Some(listener));
        on_cleanup(move || {
            listener_holder.set_value(None);
        });
    }

    let apply_mute = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if mute_saving.get_untracked() {
            return;
        }
        let target_uid = mute_user_id.get_untracked();
        if target_uid.trim().is_empty() {
            mod_error.set(Some("Select a user to timeout.".to_string()));
            return;
        }
        let reason_raw = mute_reason.get_untracked().trim().to_string();
        let req = CreateMuteRequest {
            user_id: target_uid,
            duration_minutes: mute_minutes.get_untracked(),
            reason: (!reason_raw.is_empty()).then_some(reason_raw),
        };
        mute_saving.set(true);
        mod_error.set(None);
        spawn_local(async move {
            let res = api_post::<CreateMuteRequest, UserMute>("/api/hub/admin/mutes", &req).await;
            let _ = mute_saving.try_set(false);
            match res {
                Ok(created) => {
                    mute_reason.try_set(String::new());
                    ctx.show_toast(
                        "ok",
                        format!("Timed out {} in Discuss", created.user.display_name),
                    );
                    load_moderation();
                }
                Err(err) => {
                    mod_error.try_set(Some(err.message));
                }
            }
        });
    };

    let remove_mute = move |uid: String| {
        spawn_local(async move {
            let url = format!("/api/hub/admin/mutes/{uid}");
            match api_delete::<serde_json::Value>(&url).await {
                Ok(_) => {
                    ctx.show_toast("ok", "Chat timeout removed");
                    load_moderation();
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
        });
    };

    let run_backup_now = move |_| {
        if backup_running.get_untracked() {
            return;
        }
        backup_running.set(true);
        ops_error.set(None);
        spawn_local(async move {
            let res = api_post_empty::<BackupFileInfo>("/api/hub/admin/backups/run").await;
            let _ = backup_running.try_set(false);
            match res {
                Ok(info) => {
                    ctx.show_toast("ok", format!("Saved {}", info.filename));
                    load_backups_and_ops();
                }
                Err(err) => {
                    ops_error.try_set(Some(err.message));
                }
            }
        });
    };

    let run_test_alert = move |_| {
        if alert_testing.get_untracked() {
            return;
        }
        alert_testing.set(true);
        alert_test_result.set(None);
        spawn_local(async move {
            let res = api_post_empty::<AlertTestResponse>("/api/hub/admin/alerts/test").await;
            let _ = alert_testing.try_set(false);
            match res {
                Ok(r) => {
                    alert_test_result.try_set(Some(r));
                }
                Err(err) => {
                    ops_error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <Show when=move || open.get()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    let on_bg = ev
                        .target()
                        .zip(ev.current_target())
                        .is_some_and(|(a, b)| a == b);
                    backdrop_pressed.set_value(on_bg);
                }
                on:click=move |ev| {
                    let on_bg = ev
                        .target()
                        .zip(ev.current_target())
                        .is_some_and(|(a, b)| a == b);
                    let pressed = backdrop_pressed.get_value();
                    backdrop_pressed.set_value(false);
                    if on_bg && pressed {
                        open.set(false);
                    }
                }
            >
                <div
                    id="admin-ops-drawer"
                    class="mh-drawer mh-ops-drawer"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="admin-ops-title"
                    tabindex="-1"
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="admin-ops-title" class="mh-dialog-title">
                                "Admin Operations"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Live media sessions, report hotspots, chat moderation, alerts, and database backups."
                            </p>
                        </div>
                        <button
                            id="admin-ops-close"
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Admin Operations"
                            on:click=move |_| open.set(false)
                        >
                            <Icon name=IconName::X class="af-icon" />
                        </button>
                    </div>

                    <div class="mh-ops-tabs" role="tablist" aria-label="Operations sections">
                        {[
                            (OpsTab::Pulse, "Live pulse", IconName::Activity),
                            (OpsTab::Insights, "Insights", IconName::BarChart2),
                            (OpsTab::Moderation, "Moderation", IconName::VolumeX),
                            (OpsTab::Backups, "Backups & Alerts", IconName::Database),
                        ]
                        .into_iter()
                        .map(|(tab, label, icon)| {
                            view! {
                                <button
                                    type="button"
                                    role="tab"
                                    class=move || {
                                        if active_tab.get() == tab {
                                            "mh-ops-tab mh-ops-tab--active"
                                        } else {
                                            "mh-ops-tab"
                                        }
                                    }
                                    aria-selected=move || (active_tab.get() == tab).to_string()
                                    on:click=move |_| active_tab.set(tab)
                                >
                                    <Icon name=icon class="af-icon--sm" />
                                    <span>{label}</span>
                                </button>
                            }
                        })
                        .collect_view()}
                    </div>

                    <div class="mh-dialog-body mh-ops-body">
                        {move || match active_tab.get() {
                            OpsTab::Pulse => view! {
                                <div class="mh-ops-panel">
                                    <div class="mh-ops-bar">
                                        <span class="mh-ops-caption">
                                            {move || {
                                                pulse_data.with(|p| match p {
                                                    Some(data) if data.demo_mode => "Demo pulse · auto-refreshes every 10s".to_string(),
                                                    Some(data) => format!("Updated {} · auto-refreshes every 10s", fmt_relative_time(&data.fetched_at)),
                                                    None => "Querying Jellyfin sessions...".to_string(),
                                                })
                                            }}
                                        </span>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            disabled=move || pulse_loading.get()
                                            on:click=move |_| load_pulse(false)
                                        >
                                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            <span>"Refresh"</span>
                                        </button>
                                    </div>

                                    {move || pulse_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Could not load Live Pulse" body=err />
                                    })}

                                    {move || {
                                        let Some(p) = pulse_data.get() else {
                                            return view! { <div class="af-v2-empty"><p class="af-v2-empty-hint">"Loading active sessions..."</p></div> }.into_any();
                                        };
                                        let active_s = Signal::derive(move || pulse_data.get().map(|d| d.active_streams.to_string()).unwrap_or_default());
                                        let direct_s = Signal::derive(move || pulse_data.get().map(|d| d.direct_play_count.to_string()).unwrap_or_default());
                                        let trans_s = Signal::derive(move || pulse_data.get().map(|d| d.transcode_count.to_string()).unwrap_or_default());
                                        let tuner_s = Signal::derive(move || {
                                            pulse_data.get().map(|d| match (d.active_tuners, d.total_tuners) {
                                                (Some(a), Some(t)) => format!("{a}/{t}"),
                                                (Some(a), None) => format!("{a} live"),
                                                _ => "Idle".to_string(),
                                            }).unwrap_or_default()
                                        });
                                        let tuner_caption = match (p.active_tuners, p.total_tuners) {
                                            (Some(_), Some(_)) => "Active / total tuners",
                                            (Some(_), None) => "Active Live TV feeds",
                                            _ => "Live TV idle",
                                        };
                                        let transcode_tone = if p.transcode_count > 0 { "warn" } else { "ok" };
                                        let active_meta = if p.paused_streams > 0 {
                                            format!("{} paused", p.paused_streams)
                                        } else {
                                            "Playing now".to_string()
                                        };
                                        let direct_meta = format!("+ {} direct stream", p.direct_stream_count);
                                        let trans_meta = if p.transcode_count > 0 {
                                            "Check CPU/tone-map".to_string()
                                        } else {
                                            "No active transcodes".to_string()
                                        };

                                        view! {
                                            <div class="mh-ops-kpis">
                                                <KpiTile label="Active streams" value=active_s meta=active_meta tone="accent" dot=true />
                                                <KpiTile label="Direct Play" value=direct_s meta=direct_meta tone="ok" dot=true />
                                                <KpiTile label="Transcoding" value=trans_s meta=trans_meta tone=transcode_tone dot=true />
                                                <KpiTile label="Live TV tuners" value=tuner_s meta=tuner_caption.to_string() />
                                            </div>

                                            {if p.streams.is_empty() {
                                                view! {
                                                    <EmptyState
                                                        icon=IconName::Activity
                                                        title=if p.jellyfin_reachable { "No active streams right now" } else { "Jellyfin not connected" }
                                                        hint=if p.jellyfin_reachable {
                                                            "Active Jellyfin sessions will appear here with Direct Play vs. transcode breakdown."
                                                        } else {
                                                            "Configure JELLYFIN_URL and JELLYFIN_API_KEY to inspect live streams."
                                                        }
                                                    />
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <div class="mh-pulse-list">
                                                        {p.streams.into_iter().map(|s| {
                                                            let method_tone = match s.play_method {
                                                                PlayMethodKind::DirectPlay => "ok",
                                                                PlayMethodKind::DirectStream => "accent",
                                                                PlayMethodKind::Transcode => "warn",
                                                                PlayMethodKind::Unknown => "neutral",
                                                            };
                                                            let bitrate = s.bitrate_kbps.map(|k| format!("{:.1} Mbps", k as f64 / 1000.0));
                                                            let codecs = match (s.video_codec.as_deref(), s.audio_codec.as_deref()) {
                                                                (Some(v), Some(a)) => Some(format!("{v} / {a}")),
                                                                (Some(v), None) => Some(v.to_string()),
                                                                (None, Some(a)) => Some(a.to_string()),
                                                                _ => None,
                                                            };
                                                            view! {
                                                                <article class="mh-pulse-stream">
                                                                    <div class="mh-pulse-stream-top">
                                                                        <div class="mh-pulse-stream-title">
                                                                            <strong>{s.media_title}</strong>
                                                                            {s.media_detail.map(|d| view! { <span class="mh-muted">{format!(" · {d}")}</span> })}
                                                                        </div>
                                                                        <div class="mh-pulse-badges">
                                                                            <Chip tone=method_tone xs=true>{s.play_method.label()}</Chip>
                                                                            {s.is_live.then(|| view! { <Chip tone="accent" xs=true>"Live TV"</Chip> })}
                                                                            {s.is_paused.then(|| view! { <Chip tone="neutral" xs=true>"Paused"</Chip> })}
                                                                            {s.subtitle_burn_in.then(|| view! { <Chip tone="bad" xs=true>"Sub burn-in"</Chip> })}
                                                                        </div>
                                                                    </div>
                                                                    <div class="mh-pulse-stream-meta">
                                                                        <span>{s.username}</span>
                                                                        <span aria-hidden="true">"·"</span>
                                                                        <span>{format!("{} · {}", s.client_name, s.device_name)}</span>
                                                                        {codecs.map(|c| view! { <> <span aria-hidden="true">"·"</span><span>{c}</span> </> })}
                                                                        {bitrate.map(|b| view! { <> <span aria-hidden="true">"·"</span><span>{b}</span> </> })}
                                                                        {s.position_label.map(|pos| view! { <> <span aria-hidden="true">"·"</span><span>{pos}</span> </> })}
                                                                    </div>
                                                                    {(!s.transcode_reasons.is_empty()).then(|| {
                                                                        let reasons: Vec<String> = s
                                                                            .transcode_reasons
                                                                            .iter()
                                                                            .map(|r| humanize_transcode_reason(r))
                                                                            .filter(|r| !r.is_empty())
                                                                            .collect();
                                                                        view! {
                                                                            <div class="mh-pulse-reasons">
                                                                                {reasons.join(" · ")}
                                                                            </div>
                                                                        }
                                                                    })}
                                                                </article>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            }}
                                        }.into_any()
                                    }}
                                </div>
                            }.into_any(),

                            OpsTab::Insights => view! {
                                <div class="mh-ops-panel">
                                    <div class="mh-ops-bar">
                                        <span class="mh-ops-caption">"Platform & symptom hotspots"</span>
                                        <div class="af-v2-seg" role="group" aria-label="Insights window">
                                            {[7i64, 30, 90].into_iter().map(|days| {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class=move || if insights_days.get() == days { "af-v2-seg-btn af-v2-seg-btn--active" } else { "af-v2-seg-btn" }
                                                        on:click=move |_| {
                                                            insights_days.set(days);
                                                            load_insights(days);
                                                        }
                                                    >
                                                        {format!("{days}d")}
                                                    </button>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>

                                    {move || insights_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Failed to load usage insights" body=err />
                                    })}

                                    {move || {
                                        let Some(ins) = insights_data.get() else {
                                            return view! { <div class="af-v2-empty"><p class="af-v2-empty-hint">{if insights_loading.get() { "Loading report breakdown..." } else { "Select a window above." }}</p></div> }.into_any();
                                        };
                                        view! {
                                            <>
                                                <dl class="af-v2-facts mh-ops-facts">
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Reports"</dt>
                                                        <dd class="af-v2-fact-value">{ins.total_tickets.to_string()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Open / active"</dt>
                                                        <dd class="af-v2-fact-value">{ins.open_tickets.to_string()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Outages"</dt>
                                                        <dd class="af-v2-fact-value">{ins.outage_tickets.to_string()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Avg resolve"</dt>
                                                        <dd class="af-v2-fact-value">
                                                            {ins.avg_resolution_hours.map(|h| format!("{h:.1}h")).unwrap_or_else(|| "—".to_string())}
                                                        </dd>
                                                    </div>
                                                </dl>

                                                <section class="mh-ops-card">
                                                    <h4 class="mh-ops-card-title">"Reports by device"</h4>
                                                    {if ins.by_platform.is_empty() {
                                                        view! { <p class="af-v2-hint">"No reports in this window yet."</p> }.into_any()
                                                    } else {
                                                        view! {
                                                            <div class="mh-insight-bars">
                                                                {ins.by_platform.into_iter().map(|row| {
                                                                    let pct = row.share_pct.clamp(0, 100);
                                                                    let slug = row.platform.as_str().to_string();
                                                                    let count_word = if row.ticket_count == 1 { "report" } else { "reports" };
                                                                    view! {
                                                                        <button
                                                                            type="button"
                                                                            class="mh-insight-row"
                                                                            title="Filter Help & Fixes by this device"
                                                                            on:click=move |_| {
                                                                                open.set(false);
                                                                                ctx.navigate(&format!("/issues?platform={slug}"));
                                                                            }
                                                                        >
                                                                            <div class="mh-insight-row-top">
                                                                                <span class="mh-insight-label">{row.platform.label()}</span>
                                                                                <span class="mh-insight-meta">
                                                                                    {format!("{} {count_word} ({pct}%)", row.ticket_count)}
                                                                                    {(row.open_count > 0).then(|| format!(" · {} open", row.open_count))}
                                                                                </span>
                                                                            </div>
                                                                            <div class="mh-insight-track" aria-hidden="true">
                                                                                <span class="mh-insight-fill" style:width=format!("{}%", pct.max(4)) />
                                                                            </div>
                                                                            {row.top_symptom.map(|sym| view! {
                                                                                <span class="mh-insight-sub">{format!("Top symptom: {sym}")}</span>
                                                                            })}
                                                                        </button>
                                                                    }
                                                                }).collect_view()}
                                                            </div>
                                                        }.into_any()
                                                    }}
                                                </section>

                                                <div class="mh-ops-two-col">
                                                    <section class="mh-ops-card">
                                                        <h4 class="mh-ops-card-title">"Top symptoms"</h4>
                                                        {if ins.by_symptom.is_empty() {
                                                            view! { <p class="af-v2-hint">"None yet."</p> }.into_any()
                                                        } else {
                                                            view! {
                                                                <ul class="mh-ops-kv-list">
                                                                    {ins.by_symptom.into_iter().map(|r| view! {
                                                                        <li><span>{r.label}</span><strong>{r.count.to_string()}</strong></li>
                                                                    }).collect_view()}
                                                                </ul>
                                                            }.into_any()
                                                        }}
                                                    </section>
                                                    <section class="mh-ops-card">
                                                        <h4 class="mh-ops-card-title">"Most reported titles"</h4>
                                                        {if ins.top_media_titles.is_empty() {
                                                            view! { <p class="af-v2-hint">"None yet."</p> }.into_any()
                                                        } else {
                                                            view! {
                                                                <ul class="mh-ops-kv-list">
                                                                    {ins.top_media_titles.into_iter().map(|r| view! {
                                                                        <li><span>{r.label}</span><strong>{r.count.to_string()}</strong></li>
                                                                    }).collect_view()}
                                                                </ul>
                                                            }.into_any()
                                                        }}
                                                    </section>
                                                </div>
                                            </>
                                        }.into_any()
                                    }}
                                </div>
                            }.into_any(),

                            OpsTab::Moderation => view! {
                                <div class="mh-ops-panel">
                                    {move || mod_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Moderation error" body=err />
                                    })}

                                    <section class="mh-ops-card">
                                        <h4 class="mh-ops-card-title">"Timeout user in Discuss"</h4>
                                        <form class="mh-ops-form" on:submit=apply_mute>
                                            <div class="af-v2-field-row">
                                                <div class="af-v2-field">
                                                    <label class="af-v2-label" for="ops-mute-user">"Member"</label>
                                                    <select
                                                        id="ops-mute-user"
                                                        class="af-v2-select"
                                                        prop:value=move || mute_user_id.get()
                                                        on:change=move |ev| mute_user_id.set(event_target_value(&ev))
                                                    >
                                                        {move || {
                                                            let members: Vec<UserSummary> = users_list.get().into_iter().filter(|u| !u.is_admin).collect();
                                                            if members.is_empty() {
                                                                view! { <option value="">"No non-admin members"</option> }.into_any()
                                                            } else {
                                                                 members.into_iter().map(|u| {
                                                                    view! { <option value=u.id>{format!("{} (@{})", clean_display_name(&u.display_name), u.username)}</option> }
                                                                }).collect_view().into_any()
                                                            }
                                                        }}
                                                    </select>
                                                </div>
                                                <div class="af-v2-field">
                                                    <label class="af-v2-label" for="ops-mute-duration">"Duration"</label>
                                                    <select
                                                        id="ops-mute-duration"
                                                        class="af-v2-select"
                                                        prop:value=move || mute_minutes.get().to_string()
                                                        on:change=move |ev| {
                                                            if let Ok(mins) = event_target_value(&ev).parse::<i64>() {
                                                                mute_minutes.set(mins);
                                                            }
                                                        }
                                                    >
                                                        <option value="15">"15 minutes"</option>
                                                        <option value="60">"1 hour"</option>
                                                        <option value="1440">"24 hours"</option>
                                                        <option value="10080">"7 days"</option>
                                                    </select>
                                                </div>
                                            </div>
                                            <div class="af-v2-field">
                                                <label class="af-v2-label" for="ops-mute-reason">"Reason (optional)"</label>
                                                <input
                                                    id="ops-mute-reason"
                                                    type="text"
                                                    class="af-v2-input"
                                                    maxlength=MAX_MUTE_REASON_CHARS as i64
                                                    placeholder="e.g. Unmarked spoilers in #movies"
                                                    prop:value=move || mute_reason.get()
                                                    on:input=move |ev| mute_reason.set(event_target_value(&ev))
                                                />
                                            </div>
                                            <div class="af-v2-toolbar-group">
                                                <button
                                                    type="submit"
                                                    class="af-v2-btn-primary af-v2-btn-primary--sm"
                                                    disabled=move || mute_saving.get()
                                                >
                                                    <Icon name=IconName::VolumeX class="af-icon--sm" />
                                                    <span>{move || if mute_saving.get() { "Applying..." } else { "Apply timeout" }}</span>
                                                </button>
                                            </div>
                                        </form>
                                    </section>

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h4 class="mh-ops-card-title">"Active timeouts"</h4>
                                            <button type="button" class="af-v2-btn af-v2-btn--xs" data-variant="ghost" disabled=move || mod_loading.get() on:click=move |_| load_moderation()>
                                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            </button>
                                        </div>
                                        {move || {
                                            let mutes = mutes_list.get();
                                            if mutes.is_empty() {
                                                view! { <p class="af-v2-hint">"No members are currently timed out."</p> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="mh-ops-list">
                                                        {mutes.into_iter().map(|m| {
                                                            let uid = m.user.id.clone();
                                                            view! {
                                                                <div class="mh-ops-list-row">
                                                                    <div>
                                                                        <strong>{clean_display_name(&m.user.display_name)}</strong>
                                                                        <span class="mh-muted">{format!(" (@{}) · until {}", m.user.username, fmt_date_time(&m.muted_until))}</span>
                                                                        {m.reason.map(|r| view! { <div class="mh-ops-subtext">{r}</div> })}
                                                                    </div>
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn af-v2-btn--xs"
                                                                        on:click=move |_| remove_mute(uid.clone())
                                                                    >
                                                                        "Remove"
                                                                    </button>
                                                                </div>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            }
                                        }}
                                    </section>

                                    <section class="mh-ops-card">
                                        <h4 class="mh-ops-card-title">"Admin audit trail"</h4>
                                        {move || {
                                            let entries = audit_list.get();
                                            if entries.is_empty() {
                                                view! { <p class="af-v2-hint">"No admin actions recorded yet."</p> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="mh-ops-list">
                                                        {entries.into_iter().map(|entry| {
                                                            view! {
                                                                <div class="mh-audit-row">
                                                                    <div class="mh-audit-head">
                                                                        <Chip tone="neutral" xs=true>{entry.action}</Chip>
                                                                        <span class="mh-muted">{format!("{} · {}", entry.actor_name, fmt_relative_time(&entry.created_at))}</span>
                                                                    </div>
                                                                    <div class="mh-audit-summary">{entry.summary}</div>
                                                                </div>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            }
                                        }}
                                    </section>
                                </div>
                            }.into_any(),

                            OpsTab::Backups => view! {
                                <div class="mh-ops-panel">
                                    {move || ops_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Operations request failed" body=err />
                                    })}

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h4 class="mh-ops-card-title">"Outbound alerts & webhooks"</h4>
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                disabled=move || alert_testing.get() || ops_loading.get()
                                                on:click=run_test_alert
                                            >
                                                <Icon name=IconName::BellRing class="af-icon--sm" />
                                                <span>{move || if alert_testing.get() { "Sending..." } else { "Send test alert" }}</span>
                                            </button>
                                        </div>

                                        {move || ops_status.get().map(|st| {
                                            let ch = if st.alert_channels.is_empty() {
                                                "None configured".to_string()
                                            } else {
                                                st.alert_channels.join(", ")
                                            };
                                            view! {
                                                <dl class="af-v2-facts mh-ops-facts">
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Alert targets"</dt>
                                                        <dd class="af-v2-fact-value">{ch}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Vote spike threshold"</dt>
                                                        <dd class="af-v2-fact-value">{format!("{}+ votes", st.alert_vote_threshold)}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Just Added webhook"</dt>
                                                        <dd class="af-v2-fact-value">
                                                            {if st.ingest_webhook_configured {
                                                                format!("Enabled ({}s debounce · {} posts/7d)", st.ingest_debounce_secs, st.recent_ingest_posts)
                                                            } else {
                                                                "Not configured".to_string()
                                                            }}
                                                        </dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Chat rate limit"</dt>
                                                        <dd class="af-v2-fact-value">{format!("{} msgs / {}s", st.chat_rate_limit_max, st.chat_rate_limit_window_secs)}</dd>
                                                    </div>
                                                </dl>
                                            }
                                        })}

                                        {move || alert_test_result.get().map(|res| {
                                            if res.attempted == 0 {
                                                view! {
                                                    <Callout tone="warn" title="No alert webhook channels configured" body="Set Discord, ntfy, Pushover, Gotify, or Telegram env vars in .env to enable push alerts." />
                                                }.into_any()
                                            } else if res.errors.is_empty() {
                                                view! {
                                                    <Callout tone="ok" title="Test alert sent" body=format!("Delivered to {}/{} channel(s): {}", res.succeeded, res.attempted, res.channels.join(", ")) />
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <Callout tone="bad" title="Alert delivery partial failure" body=res.errors.join(" · ") />
                                                }.into_any()
                                            }
                                        })}
                                    </section>

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h4 class="mh-ops-card-title">"Automatic database backups"</h4>
                                            <button
                                                type="button"
                                                class="af-v2-btn-primary af-v2-btn-primary--sm"
                                                disabled=move || backup_running.get()
                                                on:click=run_backup_now
                                            >
                                                <Icon name=IconName::Database class="af-icon--sm" />
                                                <span>{move || if backup_running.get() { "Backing up..." } else { "Run backup now" }}</span>
                                            </button>
                                        </div>

                                        {move || backups_data.get().map(|b| view! {
                                            <>
                                                <p class="af-v2-hint">
                                                    {format!(
                                                        "{} · every {}h · keeping newest {} in {}",
                                                        if b.enabled { "Automatic" } else { "Manual only" },
                                                        b.interval_hours,
                                                        b.retain_count,
                                                        b.backup_dir
                                                    )}
                                                </p>
                                                {if b.backups.is_empty() {
                                                    view! { <p class="af-v2-hint">"No backups saved yet. Click Run backup now to create a snapshot."</p> }.into_any()
                                                } else {
                                                    view! {
                                                        <div class="mh-ops-list">
                                                            {b.backups.into_iter().map(|f| {
                                                                let size_label = if f.bytes >= 1_048_576 {
                                                                    format!("{:.1} MB", f.bytes as f64 / 1_048_576.0)
                                                                } else {
                                                                    format!("{} KB", (f.bytes / 1024).max(1))
                                                                };
                                                                view! {
                                                                    <div class="mh-ops-list-row">
                                                                        <code>{f.filename}</code>
                                                                        <span class="mh-muted">{format!("{size_label} · {}", fmt_date_time(&f.created_at))}</span>
                                                                    </div>
                                                                }
                                                            }).collect_view()}
                                                        </div>
                                                    }.into_any()
                                                }}
                                            </>
                                        })}
                                    </section>
                                </div>
                            }.into_any(),
                        }}
                    </div>
                </div>
            </div>
        </Show>
    }
}
