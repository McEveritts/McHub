//! Docked side panels (wide/landscape) and modal bottom/right sheets (compact) for episodes,
//! chapters, channels, and watch-party chat.

use std::cell::Cell;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{ticks_to_secs, PlayerQueueEntry};
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, KeyboardEvent, MouseEvent, PointerEvent};

use crate::icons::{Icon, IconName};
use crate::player::integrations::WatchPartyPanel;
use crate::player::{PlayerController, PlayerStatus};

use super::format::{
    chapter_index_at, episode_short_badge, format_duration_short, format_episode_code_padded,
    format_time, group_episodes_by_season, season_heading, split_channel_title,
};
use super::state::{
    focus_initial_in, is_desktop_pointer, is_portrait_bottom_sheet, trap_tab_focus, PlayerPanel,
    UiState,
};

const SHEET_DISMISS_DRAG_PX: f64 = 64.0;

#[component]
fn SheetThumb(
    image_url: Option<String>,
    badge: String,
    #[prop(into)] is_current: Signal<bool>,
    played: bool,
    #[prop(into)] progress_pct: Signal<Option<u8>>,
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
                        decoding="async"
                        on:error=move |_| failed.set(true)
                    />
                }
                .into_any(),
                _ => {
                    let badge_text = badge.clone();
                    view! {
                        <span class="mh-player-sheet-thumb-fallback">
                            {move || {
                                if is_current.get() {
                                    view! { <Icon name=IconName::Play class="af-icon--sm" /> }.into_any()
                                } else {
                                    view! { <span>{badge_text.clone()}</span> }.into_any()
                                }
                            }}
                        </span>
                    }
                    .into_any()
                }
            }}
            {played.then(|| view! {
                <span class="mh-player-thumb-done">
                    <Icon name=IconName::Check class="af-icon--sm" />
                </span>
            })}
            <Show when=move || progress_pct.get().is_some()>
                <span class="mh-player-thumb-bar">
                    <span
                        class="mh-player-thumb-bar-fill"
                        style:transform=move || {
                            let pct = progress_pct.get().unwrap_or(0).min(100);
                            format!("scaleX({:.2})", f64::from(pct) / 100.0)
                        }
                    ></span>
                </span>
            </Show>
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
    let current_id = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().map(|i| i.item.id.clone()))
            .unwrap_or_default()
    });
    let current_selector = Selector::new(move || current_id.get());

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
                let multi_season = grouped.len() > 1;
                let show_headers = multi_season || grouped[0].0.is_some();
                grouped
                    .into_iter()
                    .map(|(season, entries)| {
                        let heading = season_heading(season);
                        let entry_count = entries.len();
                        let sel = current_selector.clone();
                        view! {
                            <section class="mh-player-season-group" aria-label=heading.clone()>
                                {show_headers.then(|| {
                                    view! {
                                        <h3 class="mh-player-season-heading">
                                            <span>{heading.clone()}</span>
                                            {multi_season.then(|| view! {
                                                <span class="mh-player-season-count">{entry_count}</span>
                                            })}
                                        </h3>
                                    }
                                })}
                                <div class="mh-player-sheet-list">
                                    {entries
                                        .into_iter()
                                        .enumerate()
                                        .map(|(idx, entry)| {
                                            render_episode_row(
                                                controller,
                                                ui,
                                                sel.clone(),
                                                idx,
                                                entry,
                                            )
                                        })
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
    current_selector: Selector<String>,
    idx: usize,
    entry: PlayerQueueEntry,
) -> impl IntoView {
    let id = entry.id.clone();
    let id_curr = id.clone();
    let is_current = Memo::new(move |_| current_selector.selected(&id_curr));
    let code = format_episode_code_padded(entry.season_number, entry.episode_number)
        .or_else(|| entry.subtitle.clone())
        .unwrap_or_else(|| format!("Episode {}", idx + 1));
    let badge = episode_short_badge(entry.episode_number, idx);
    let runtime_ticks = entry.runtime_ticks;
    let runtime = runtime_ticks.map(format_duration_short).unwrap_or_default();
    let played = entry.played;

    // Suppress static progress bar on already-watched episodes (`entry.played && !is_current`).
    let static_pct: Option<u8> = if played {
        None
    } else {
        entry
            .played_percentage
            .or_else(|| {
                let rt = runtime_ticks?;
                if rt > 0 && entry.resume_position_ticks > 0 {
                    Some((entry.resume_position_ticks as f64 / rt as f64 * 100.0) as f32)
                } else {
                    None
                }
            })
            .filter(|p| p.is_finite() && *p > 0.5)
            .map(|p| p.clamp(0.0, 100.0).round() as u8)
            .filter(|p| *p > 0)
    };

    // Quantized integer percent (0..=100) so only the active row updates (~once per 1% progress).
    let live_pct = Memo::new(move |_| -> Option<u8> {
        if !is_current.get() {
            return static_pct;
        }
        let status = controller.status.get();
        if !matches!(
            status,
            PlayerStatus::Playing
                | PlayerStatus::Paused
                | PlayerStatus::Buffering
                | PlayerStatus::Ended
        ) {
            return static_pct;
        }
        let dur = controller
            .duration_secs
            .get()
            .filter(|d| d.is_finite() && *d > 0.0)
            .or_else(|| {
                runtime_ticks
                    .map(ticks_to_secs)
                    .filter(|d| d.is_finite() && *d > 0.0)
            });
        let pos = controller.position_secs.get();
        match dur {
            Some(d) if pos.is_finite() => {
                let pct = ((pos.max(0.0) / d) * 100.0).clamp(0.0, 100.0).round() as u8;
                (pct > 0).then_some(pct)
            }
            _ => static_pct,
        }
    });

    let title = entry.title.clone();
    let announce_title = title.clone();

    view! {
        <button
            type="button"
            class="mh-player-ep-row"
            class:mh-player-ep-row--active=move || is_current.get()
            aria-current=move || is_current.get().then_some("true")
            on:click=move |ev: MouseEvent| {
                if is_current.get_untracked() {
                    if ui.compact_viewport.get_untracked() {
                        ui.close_panel_for(ev.detail() == 0, Some(controller));
                    }
                    return;
                }
                controller.play_item(&id, None);
                ui.announce(format!("Playing {announce_title}"));
                if ui.compact_viewport.get_untracked() {
                    ui.close_panel_for(ev.detail() == 0, Some(controller));
                }
            }
        >
            <SheetThumb
                image_url=entry.image_url
                badge=badge
                is_current=is_current
                played=played
                progress_pct=live_pct
            />
            <span class="mh-player-ep-copy">
                <span class="mh-player-ep-title">{title}</span>
                <span class="mh-player-ep-meta">
                    <span>{code}</span>
                    {(!runtime.is_empty()).then(|| view! {
                        <span aria-hidden="true">"·"</span>
                        <span>{runtime}</span>
                    })}
                    {move || {
                        if is_current.get() {
                            if controller.status.get() == PlayerStatus::Paused {
                                view! { <span class="mh-player-tag">"Paused"</span> }.into_any()
                            } else {
                                view! { <span class="mh-player-tag" data-tone="accent">"Watching"</span> }.into_any()
                            }
                        } else if played {
                            view! { <span class="mh-player-tag" data-tone="ok">"Watched"</span> }.into_any()
                        } else {
                            ().into_any()
                        }
                    }}
                </span>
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

    // Single binary-search Memo + O(1) Selector so only the departing and arriving chapters notify.
    let active_chapter = Memo::new(move |_| {
        let pos = controller.position_secs.get();
        controller
            .item
            .with(|item| chapter_index_at(&item.as_ref()?.chapters, pos))
    });
    let chapter_selector = Selector::new(move || active_chapter.get());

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
                                let sel = chapter_selector.clone();
                                let is_active = Memo::new(move |_| sel.selected(&Some(idx)));
                                view! {
                                    <button
                                        type="button"
                                        class="mh-player-chapter-row"
                                        class:mh-player-chapter-row--active=move || is_active.get()
                                        aria-current=move || is_active.get().then_some("true")
                                        on:click=move |ev: MouseEvent| {
                                            controller.seek_to(start);
                                            ui.announce(format!("Jumped to {announce_name}"));
                                            if ui.compact_viewport.get_untracked() {
                                                ui.close_panel_for(ev.detail() == 0, Some(controller));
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

    let current_id = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().map(|i| i.item.id.clone()))
            .unwrap_or_default()
    });
    let current_ch_num = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().and_then(|i| i.item.channel_number.clone()))
    });
    let id_selector = Selector::new(move || current_id.get());
    let ch_selector = Selector::new(move || current_ch_num.get());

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
                                let id_sel = id_selector.clone();
                                let ch_sel = ch_selector.clone();
                                let is_current = Memo::new(move |_| {
                                    id_sel.selected(&id_cmp)
                                        || (ch_num_cmp.is_some() && ch_sel.selected(&ch_num_cmp))
                                });
                                view! {
                                    <button
                                        type="button"
                                        class="mh-player-channel-row"
                                        class:mh-player-channel-row--active=move || is_current.get()
                                        aria-current=move || is_current.get().then_some("true")
                                        on:click=move |ev: MouseEvent| {
                                            if is_current.get_untracked() {
                                                if ui.compact_viewport.get_untracked() {
                                                    ui.close_panel_for(ev.detail() == 0, Some(controller));
                                                }
                                                return;
                                            }
                                            controller.play_item(&id, None);
                                            ui.announce(format!("Tuned to {announce_name}"));
                                            if ui.compact_viewport.get_untracked() {
                                                ui.close_panel_for(ev.detail() == 0, Some(controller));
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
                                            {move || {
                                                if controller.status.get() == PlayerStatus::Paused {
                                                    view! { <span class="mh-player-tag">"Paused"</span> }.into_any()
                                                } else {
                                                    view! { <span class="mh-player-tag" data-tone="accent">"Watching"</span> }.into_any()
                                                }
                                            }}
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

fn panel_title(panel: PlayerPanel) -> &'static str {
    match panel {
        PlayerPanel::Episodes => "Episodes",
        PlayerPanel::Chapters => "Chapters",
        PlayerPanel::Channels => "Channels",
        PlayerPanel::Chat => "Chat",
    }
}

#[component]
pub fn PlayerPanelHost(controller: PlayerController, ui: UiState) -> impl IntoView {
    let ctx = crate::app();
    let sheet_ref = NodeRef::<leptos::html::Aside>::new();
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let chat_subtitle = RwSignal::new(Option::<String>::None);
    let drag_state = StoredValue::new_local(Cell::new(Option::<(i32, f64)>::None));
    let drag_offset_y = RwSignal::new(0.0_f64);

    on_cleanup(move || {
        let _ = focus_timer.try_update_value(|slot| slot.take());
    });

    // Single focus owner for all side/bottom sheets:
    // - Chat on desktop/fine-pointer focuses the composer textarea;
    // - Chat on touch focuses the close button (no virtual keyboard pop);
    // - Episodes/Chapters/Channels focus the active row or first body button.
    Effect::new(move |_| {
        drag_state.with_value(|c| c.set(None));
        drag_offset_y.set(0.0);
        let Some(panel) = ui.active_panel.get() else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
            return;
        };
        let is_list = panel != PlayerPanel::Chat;
        let prefer = if is_list {
            Some(".mh-player-sheet-body button")
        } else if is_desktop_pointer() {
            Some(".mh-wp-input:not(:disabled)")
        } else {
            Some(".mh-player-menu-close")
        };
        let timer = Timeout::new(0, move || {
            let Some(el) = sheet_ref.try_get_untracked().flatten() else {
                return;
            };
            let container: &Element = el.as_ref();
            // Lists open on the current episode, chapter, or channel, centred, so a long season
            // doesn't start at episode 1 (and a second Enter doesn't switch to it).
            if is_list {
                let current = container
                    .query_selector(".mh-player-sheet-body [aria-current='true']")
                    .ok()
                    .flatten()
                    .and_then(|row| row.dyn_into::<HtmlElement>().ok());
                if let Some(row) = current {
                    let opts = web_sys::ScrollIntoViewOptions::new();
                    opts.set_block(web_sys::ScrollLogicalPosition::Center);
                    row.scroll_into_view_with_scroll_into_view_options(&opts);
                    let _ = row.focus();
                    return;
                }
            }
            focus_initial_in(container, prefer);
        });
        let _ = focus_timer.try_set_value(Some(timer));
    });

    let on_key_down = move |ev: KeyboardEvent| {
        if ev.is_composing() {
            return;
        }
        if ui.is_active_panel_modal_untracked() {
            if let Some(el) = sheet_ref.get_untracked() {
                trap_tab_focus(el.as_ref(), &ev);
            }
        }
    };

    let on_drag_pointer_down = move |ev: PointerEvent| {
        // Only modal sheets drag to dismiss; docked Chat keeps its header for normal touches.
        if !is_portrait_bottom_sheet() || !ui.is_active_panel_modal_untracked() {
            return;
        }
        if ev.button() != 0 && ev.pointer_type() == "mouse" {
            return;
        }
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        let in_drag_zone = target
            .closest(".mh-player-sheet-grip, .mh-player-sheet-head")
            .ok()
            .flatten()
            .is_some();
        let on_button = target.closest("button").ok().flatten().is_some();
        if !in_drag_zone || on_button {
            return;
        }
        if let Some(aside_el) = sheet_ref.get_untracked() {
            let _ = aside_el.set_pointer_capture(ev.pointer_id());
        }
        drag_state.with_value(|c| c.set(Some((ev.pointer_id(), f64::from(ev.client_y())))));
        drag_offset_y.set(0.0);
    };

    let on_drag_pointer_move = move |ev: PointerEvent| {
        if let Some((pid, start_y)) = drag_state.with_value(Cell::get) {
            if pid == ev.pointer_id() {
                let dy = (f64::from(ev.client_y()) - start_y).max(0.0);
                drag_offset_y.set(dy);
            }
        }
    };

    let finish_drag = move |ev: PointerEvent, allow_dismiss: bool| {
        if let Some((pid, start_y)) = drag_state.with_value(Cell::get) {
            if pid == ev.pointer_id() {
                drag_state.with_value(|c| c.set(None));
                if let Some(aside_el) = sheet_ref.get_untracked() {
                    let _ = aside_el.release_pointer_capture(pid);
                }
                let dy = (f64::from(ev.client_y()) - start_y).max(0.0);
                drag_offset_y.set(0.0);
                if allow_dismiss && dy >= SHEET_DISMISS_DRAG_PX {
                    ui.close_panel_for(false, Some(controller));
                }
            }
        }
    };

    let panel_open = Memo::new(move |_| ui.active_panel.get().is_some());
    let is_chat = Memo::new(move |_| ui.active_panel.get() == Some(PlayerPanel::Chat));
    let is_modal = Memo::new(move |_| ui.active_panel.get().is_some_and(|p| ui.is_panel_modal(p)));
    // Decoupled header count Memo so `controller.item` changes never tear down the side panel.
    let header_count = Memo::new(move |_| -> Option<usize> {
        let count = match ui.active_panel.get()? {
            PlayerPanel::Episodes | PlayerPanel::Channels => controller
                .item
                .with(|i| i.as_ref().map(|x| x.episodes.len())),
            PlayerPanel::Chapters => controller
                .item
                .with(|i| i.as_ref().map(|x| x.chapters.len())),
            PlayerPanel::Chat => None,
        };
        count.filter(|c| *c > 0)
    });
    let close_cb = Callback::new(move |()| ui.close_panel_for(true, Some(controller)));

    view! {
        <Show when=move || panel_open.get()>
            <div class="mh-player-sheet-layer">
                <Show when=move || is_modal.get()>
                    <div
                        class="mh-player-scrim mh-player-scrim--mobile"
                        aria-hidden="true"
                        on:click=move |_| ui.close_panel_for(false, Some(controller))
                    ></div>
                </Show>
                <aside
                    id="mhp-side-panel"
                    node_ref=sheet_ref
                    class="mh-player-sheet"
                    class:mh-player-sheet--chat=move || is_chat.get()
                    role=move || if is_modal.get() { "dialog" } else { "complementary" }
                    aria-modal=move || is_modal.get().then_some("true")
                    aria-label=move || ui.active_panel.get().map_or("Panel", panel_title)
                    tabindex="-1"
                    style:transform=move || {
                        let dy = drag_offset_y.get();
                        if dy > 0.5 {
                            format!("translateY({dy:.0}px)")
                        } else {
                            String::new()
                        }
                    }
                    on:keydown=on_key_down
                    on:pointerdown=on_drag_pointer_down
                    on:pointermove=on_drag_pointer_move
                    on:pointerup=move |ev: PointerEvent| finish_drag(ev, true)
                    on:pointercancel=move |ev: PointerEvent| finish_drag(ev, false)
                >
                    <span class="mh-player-sheet-grip" aria-hidden="true"></span>
                    <div class="mh-player-sheet-head">
                        <div class="mh-player-sheet-heading">
                            <div class="mh-player-sheet-title-row">
                                <h2 class="mh-player-sheet-title">
                                    {move || ui.active_panel.get().map_or("", panel_title)}
                                </h2>
                                <Show when=move || header_count.get().is_some()>
                                    <span class="mh-player-sheet-count">
                                        {move || header_count.get().unwrap_or(0)}
                                    </span>
                                </Show>
                                <Show when=move || is_chat.get() && !ctx.ws_connected.get()>
                                    <span class="mh-wp-status-tag" role="status">"Reconnecting"</span>
                                </Show>
                            </div>
                            <Show when=move || is_chat.get() && chat_subtitle.with(Option::is_some)>
                                <p
                                    class="mh-player-sheet-subtitle"
                                    title=move || chat_subtitle.get().unwrap_or_default()
                                >
                                    {move || chat_subtitle.get().unwrap_or_default()}
                                </p>
                            </Show>
                        </div>
                        <button
                            type="button"
                            class="mh-player-menu-close"
                            aria-label=move || {
                                format!(
                                    "Close {}",
                                    ui.active_panel.get().map_or("panel", panel_title)
                                )
                            }
                            on:click=move |ev: MouseEvent| {
                                ui.close_panel_for(ev.detail() == 0, Some(controller));
                            }
                        >
                            <Icon name=IconName::X />
                        </button>
                    </div>

                    {move || match ui.active_panel.get() {
                        Some(PlayerPanel::Episodes) => {
                            view! { <EpisodesBody controller=controller ui=ui /> }.into_any()
                        }
                        Some(PlayerPanel::Chapters) => {
                            view! { <ChaptersBody controller=controller ui=ui /> }.into_any()
                        }
                        Some(PlayerPanel::Channels) => {
                            view! { <ChannelsBody controller=controller ui=ui /> }.into_any()
                        }
                        Some(PlayerPanel::Chat) => view! {
                            <div class="mh-player-sheet-chat-slot">
                                <WatchPartyPanel
                                    controller=controller
                                    on_close=close_cb
                                    embedded=true
                                    channel_subtitle=chat_subtitle
                                />
                            </div>
                        }
                        .into_any(),
                        None => ().into_any(),
                    }}
                </aside>
            </div>
        </Show>
    }
}
