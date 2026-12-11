//! Side-sheet (desktop) / bottom-sheet (mobile) panels for episodes, chapters, channels, and chat.

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{ticks_to_secs, PlayerQueueEntry};
use web_sys::KeyboardEvent;

use crate::icons::{Icon, IconName};
use crate::player::integrations::WatchPartyPanel;
use crate::player::PlayerController;

use super::format::{
    episode_code, episode_short_badge, format_duration_short, format_time,
    group_episodes_by_season, season_heading, split_channel_title,
};
use super::state::{focus_initial_in, is_compact_viewport, trap_tab_focus, PlayerPanel, UiState};

#[component]
fn SheetThumb(
    image_url: Option<String>,
    badge: String,
    is_current: bool,
    played: bool,
    progress_pct: Option<f32>,
) -> impl IntoView {
    let failed = RwSignal::new(false);
    view! {
        <span class="mh-player-sheet-thumb" aria-hidden="true">
            {move || match (&image_url, failed.get()) {
                (Some(url), false) if !url.trim().is_empty() => view! {
                    <img
                        class="mh-player-sheet-thumb-img"
                        src=url.clone()
                        alt=""
                        loading="lazy"
                        on:error=move |_| failed.set(true)
                    />
                }
                .into_any(),
                _ => view! {
                    <span class="mh-player-sheet-thumb-fallback">
                        {if is_current {
                            view! { <Icon name=IconName::Play class="af-icon--sm" /> }.into_any()
                        } else {
                            view! { <span>{badge.clone()}</span> }.into_any()
                        }}
                    </span>
                }
                .into_any(),
            }}
            {played.then(|| view! {
                <span class="mh-player-thumb-done">
                    <Icon name=IconName::Check class="af-icon--sm" />
                </span>
            })}
            {progress_pct.filter(|p| *p > 0.5).map(|pct| {
                let clamped = pct.clamp(0.0, 100.0);
                view! {
                    <span class="mh-player-thumb-bar">
                        <span
                            class="mh-player-thumb-bar-fill"
                            style:width=format!("{clamped:.1}%")
                        ></span>
                    </span>
                }
            })}
        </span>
    }
}

#[component]
fn EpisodesBody(controller: PlayerController, ui: UiState) -> impl IntoView {
    let groups = Memo::new(move |_| {
        controller.item.with(|item| {
            item.as_ref()
                .map(|i| group_episodes_by_season(&i.episodes))
                .unwrap_or_default()
        })
    });
    let current_id = move || {
        controller
            .item
            .with(|item| item.as_ref().map(|i| i.item.id.clone()))
            .unwrap_or_default()
    };

    view! {
        <div class="mh-player-sheet-body af-v2-scroll">
            {move || {
                let grouped = groups.get();
                if grouped.is_empty() {
                    return view! {
                        <p class="mh-player-sheet-empty">"No episodes listed for this title."</p>
                    }
                    .into_any();
                }
                let show_headers = grouped.len() > 1 || grouped[0].0.is_some();
                grouped
                    .into_iter()
                    .map(|(season, entries)| {
                        let heading = season_heading(season);
                        view! {
                            <section class="mh-player-season-group" aria-label=heading.clone()>
                                {show_headers.then(|| {
                                    view! {
                                        <h3 class="mh-player-season-heading">
                                            <span>{heading.clone()}</span>
                                            <span class="mh-player-season-count">{entries.len()}</span>
                                        </h3>
                                    }
                                })}
                                <div class="mh-player-sheet-list">
                                    {entries
                                        .into_iter()
                                        .enumerate()
                                        .map(|(idx, entry)| render_episode_row(controller, ui, current_id, idx, entry))
                                        .collect_view()}
                                </div>
                            </section>
                        }
                    })
                    .collect_view()
                    .into_any()
            }}
        </div>
    }
}

fn render_episode_row(
    controller: PlayerController,
    ui: UiState,
    current_id: impl Fn() -> String + Copy + Send + Sync + 'static,
    idx: usize,
    entry: PlayerQueueEntry,
) -> impl IntoView {
    let id = entry.id.clone();
    let id_cmp = id.clone();
    let id_aria = id.clone();
    let id_badge = id.clone();
    let is_current_initial = current_id() == id;
    let code = episode_code(entry.season_number, entry.episode_number, true)
        .or_else(|| entry.subtitle.clone())
        .unwrap_or_else(|| format!("Episode {}", idx + 1));
    let badge = episode_short_badge(entry.episode_number, idx);
    let runtime = entry
        .runtime_ticks
        .map(format_duration_short)
        .unwrap_or_default();
    let pct = entry.played_percentage.or_else(|| {
        if entry.played {
            Some(100.0)
        } else {
            let rt = entry.runtime_ticks?;
            if rt > 0 && entry.resume_position_ticks > 0 {
                Some((entry.resume_position_ticks as f64 / rt as f64 * 100.0) as f32)
            } else {
                None
            }
        }
    });
    let played = entry.played;
    let title = entry.title.clone();
    let announce_title = title.clone();

    view! {
        <button
            type="button"
            class=move || {
                if current_id() == id_cmp {
                    "mh-player-ep-row mh-player-ep-row--active"
                } else {
                    "mh-player-ep-row"
                }
            }
            aria-current=move || (current_id() == id_aria).then_some("true")
            on:click=move |_| {
                controller.play_item(&id, None);
                ui.announce(format!("Playing {announce_title}"));
                if is_compact_viewport() {
                    ui.close_overlays();
                }
            }
        >
            <SheetThumb
                image_url=entry.image_url
                badge=badge
                is_current=is_current_initial
                played=played
                progress_pct=pct
            />
            <span class="mh-player-ep-copy">
                <span class="mh-player-ep-meta">
                    <span>{code}</span>
                    {(!runtime.is_empty()).then(|| view! { <span>{format!(" · {runtime}")}</span> })}
                    {move || {
                        if current_id() == id_badge {
                            view! { <span class="mh-player-tag" data-tone="accent">"Playing"</span> }.into_any()
                        } else if played {
                            view! { <span class="mh-player-tag" data-tone="ok">"Watched"</span> }.into_any()
                        } else {
                            ().into_any()
                        }
                    }}
                </span>
                <span class="mh-player-ep-title">{title}</span>
            </span>
        </button>
    }
}

#[component]
fn ChaptersBody(controller: PlayerController, ui: UiState) -> impl IntoView {
    let chapters = Memo::new(move |_| {
        controller.item.with(|item| {
            item.as_ref()
                .map(|i| i.chapters.clone())
                .unwrap_or_default()
        })
    });

    view! {
        <div class="mh-player-sheet-body af-v2-scroll">
            {move || {
                let list = chapters.get();
                if list.is_empty() {
                    return view! {
                        <p class="mh-player-sheet-empty">"No chapters available for this video."</p>
                    }
                    .into_any();
                }
                let any_images = list
                    .iter()
                    .any(|c| c.image_url.as_deref().is_some_and(|u| !u.trim().is_empty()));
                view! {
                    <div class="mh-player-sheet-list">
                        {list
                            .into_iter()
                            .enumerate()
                            .map(|(idx, ch)| {
                                let start = ticks_to_secs(ch.start_ticks);
                                let time_str = format_time(start);
                                let name = if ch.name.trim().is_empty() {
                                    format!("Chapter {}", idx + 1)
                                } else {
                                    ch.name.clone()
                                };
                                let announce_name = name.clone();
                                let is_active = move || controller.current_chapter_index() == Some(idx);
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if is_active() {
                                                "mh-player-chapter-row mh-player-chapter-row--active"
                                            } else {
                                                "mh-player-chapter-row"
                                            }
                                        }
                                        aria-current=move || is_active().then_some("true")
                                        on:click=move |_| {
                                            controller.seek_to(start);
                                            ui.announce(format!("Jumped to {announce_name}"));
                                            if is_compact_viewport() {
                                                ui.close_overlays();
                                            }
                                        }
                                    >
                                        {if any_images {
                                            view! {
                                                <SheetThumb
                                                    image_url=ch.image_url
                                                    badge=format!("{:02}", idx + 1)
                                                    is_current=false
                                                    played=false
                                                    progress_pct=None
                                                />
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <span class="mh-player-chapter-idx" aria-hidden="true">
                                                    {format!("{:02}", idx + 1)}
                                                </span>
                                            }
                                            .into_any()
                                        }}
                                        <span class="mh-player-chapter-name">{name}</span>
                                        <span class="mh-player-chapter-time">{time_str}</span>
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn ChannelsBody(controller: PlayerController, ui: UiState) -> impl IntoView {
    let channels = Memo::new(move |_| {
        controller.item.with(|item| {
            item.as_ref()
                .map(|i| i.episodes.clone())
                .unwrap_or_default()
        })
    });

    view! {
        <div class="mh-player-sheet-body af-v2-scroll">
            {move || {
                let list = channels.get();
                if list.is_empty() {
                    return view! {
                        <p class="mh-player-sheet-empty">"No live channels are available."</p>
                    }
                    .into_any();
                }
                view! {
                    <div class="mh-player-sheet-list">
                        {list
                            .into_iter()
                            .map(|entry| {
                                let id = entry.id.clone();
                                let id_cmp = entry.id.clone();
                                let (ch_num_opt, ch_name) = split_channel_title(&entry.title);
                                let ch_num = ch_num_opt.map(str::to_string);
                                let ch_num_cmp = ch_num.clone();
                                let ch_name = ch_name.to_string();
                                let announce_name = ch_name.clone();
                                let program = entry.subtitle.clone();
                                let is_current = Signal::derive(move || {
                                    controller.item.with(|item| {
                                        let Some(item) = item.as_ref() else {
                                            return false;
                                        };
                                        item.item.id == id_cmp
                                            || (ch_num_cmp.is_some()
                                                && item.item.channel_number == ch_num_cmp)
                                    })
                                });
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if is_current.get() {
                                                "mh-player-channel-row mh-player-channel-row--active"
                                            } else {
                                                "mh-player-channel-row"
                                            }
                                        }
                                        aria-current=move || is_current.get().then_some("true")
                                        on:click=move |_| {
                                            controller.play_item(&id, None);
                                            ui.announce(format!("Tuned to {announce_name}"));
                                            if is_compact_viewport() {
                                                ui.close_overlays();
                                            }
                                        }
                                    >
                                        {ch_num.map(|n| {
                                            view! { <span class="mh-player-channel-num">{n}</span> }
                                        })}
                                        <span class="mh-player-channel-copy">
                                            <span class="mh-player-channel-name">{ch_name}</span>
                                            {program.map(|p| {
                                                view! { <span class="mh-player-channel-prog">{p}</span> }
                                            })}
                                        </span>
                                        <Show when=move || is_current.get()>
                                            <span class="mh-player-tag" data-tone="bad">"Live"</span>
                                        </Show>
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
pub fn PlayerPanelHost(controller: PlayerController, ui: UiState) -> impl IntoView {
    let sheet_ref = NodeRef::<leptos::html::Aside>::new();

    Effect::new(move |_| {
        let Some(panel) = ui.active_panel.get() else {
            return;
        };
        let prefer = match panel {
            PlayerPanel::Episodes | PlayerPanel::Chapters | PlayerPanel::Channels => {
                Some("[aria-current='true'], .mh-player-sheet-body button")
            }
            PlayerPanel::Chat => Some("textarea, input, button"),
        };
        Timeout::new(0, move || {
            if let Some(el) = sheet_ref.get_untracked() {
                focus_initial_in(el.as_ref(), prefer);
            }
        })
        .forget();
    });

    let on_key_down = move |ev: KeyboardEvent| {
        if let Some(el) = sheet_ref.get_untracked() {
            trap_tab_focus(el.as_ref(), &ev);
        }
    };

    view! {
        {move || {
            let panel = ui.active_panel.get()?;
            let (title, count) = match panel {
                PlayerPanel::Episodes => (
                    "Episodes",
                    controller.item.with(|i| i.as_ref().map(|x| x.episodes.len())),
                ),
                PlayerPanel::Chapters => (
                    "Chapters",
                    controller.item.with(|i| i.as_ref().map(|x| x.chapters.len())),
                ),
                PlayerPanel::Channels => (
                    "Channels",
                    controller.item.with(|i| i.as_ref().map(|x| x.episodes.len())),
                ),
                PlayerPanel::Chat => ("Chat", None),
            };
            let close_cb = Callback::new(move |()| ui.close_overlays());

            Some(view! {
                <div class="mh-player-sheet-layer">
                    <div
                        class="mh-player-scrim mh-player-scrim--mobile"
                        aria-hidden="true"
                        on:click=move |_| ui.close_overlays()
                    ></div>
                    <aside
                        id="mhp-side-panel"
                        node_ref=sheet_ref
                        class=if panel == PlayerPanel::Chat {
                            "mh-player-sheet mh-player-sheet--chat"
                        } else {
                            "mh-player-sheet"
                        }
                        role="dialog"
                        aria-modal="true"
                        aria-label=title
                        on:keydown=on_key_down
                    >
                        <span class="mh-player-sheet-grip" aria-hidden="true"></span>
                        <div class="mh-player-sheet-head">
                            <div class="mh-player-sheet-heading">
                                <h2 class="mh-player-sheet-title">{title}</h2>
                                {count.filter(|c| *c > 0).map(|c| {
                                    view! { <span class="mh-player-sheet-count">{c}</span> }
                                })}
                            </div>
                            <button
                                type="button"
                                class="mh-player-menu-close"
                                aria-label=format!("Close {title}")
                                on:click=move |_| ui.close_overlays()
                            >
                                <Icon name=IconName::X />
                            </button>
                        </div>

                        {match panel {
                            PlayerPanel::Episodes => view! { <EpisodesBody controller=controller ui=ui /> }.into_any(),
                            PlayerPanel::Chapters => view! { <ChaptersBody controller=controller ui=ui /> }.into_any(),
                            PlayerPanel::Channels => view! { <ChannelsBody controller=controller ui=ui /> }.into_any(),
                            PlayerPanel::Chat => view! {
                                <div class="mh-player-sheet-chat-slot">
                                    <WatchPartyPanel controller=controller on_close=close_cb />
                                </div>
                            }
                            .into_any(),
                        }}
                    </aside>
                </div>
            })
        }}
    }
}
