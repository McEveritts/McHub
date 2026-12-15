//! Top bar, center playback/feedback HUD, and bottom transport dock.

use std::cell::{Cell, RefCell};

use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use mchub_models::secs_to_ticks;
use wasm_bindgen::JsCast;
use web_sys::{FocusEvent, HtmlInputElement, MouseEvent, PointerEvent};

use crate::icons::{Icon, IconName};
use crate::player::{
    AspectMode, PlayerController, PlayerLocalPrefs, PlayerStatus, QualityPreference, SleepTimerMode,
};
use crate::remote::PlayOnTvButton;

use super::format::{
    compute_end_epoch_ms, format_item_subtitle, format_item_subtitle_parts, format_locale_clock,
    format_rate_chip, format_remaining, format_time, progress_ratio, sleep_timer_chip_label,
};
use super::seek_bar::SeekBar;
use super::state::{
    active_element, bool_attr, element_is_focus_visible, exit_watch, focus_is_lost, is_rendered,
    set_if_changed, FeedbackSide, PlayerMenu, PlayerPanel, SettingsView, SubtitlesView,
    TimeDisplayMode, UiState,
};

const OSD_CHROME_SELECTOR: &str =
    ".mh-player-chrome, .mh-player-center-row, .mh-player-stats, .mh-player-corner-stack";

const CENTER_PLAY_ID: &str = "mhp-btn-center-play";

/// Schedule a single minute-boundary wakeup to advance the end-time clock while paused/buffering.
fn schedule_next_minute_tick(
    minute_tick: RwSignal<u64>,
    timer_slot: StoredValue<Option<Timeout>, LocalStorage>,
    active_flag: StoredValue<Cell<bool>, LocalStorage>,
) {
    if !active_flag.try_with_value(Cell::get).unwrap_or(false) {
        return;
    }
    let now = js_sys::Date::now();
    let ms_into_min = now.rem_euclid(60_000.0);
    // Add 50ms cushion so `Date::now()` is solidly inside the new minute when the timer fires.
    let delay_ms = ((60_000.0 - ms_into_min) + 50.0).clamp(250.0, 60_250.0) as u32;
    let timer = Timeout::new(delay_ms, move || {
        if !active_flag.try_with_value(Cell::get).unwrap_or(false) {
            return;
        }
        let _ = minute_tick.try_update(|n| *n = n.wrapping_add(1));
        schedule_next_minute_tick(minute_tick, timer_slot, active_flag);
    });
    let _ = timer_slot.try_set_value(Some(timer));
}

pub(super) fn on_osd_focusin(ev: &FocusEvent, ui: UiState, controller: PlayerController) {
    let kb_focus = ev
        .target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        .is_some_and(|el| element_is_focus_visible(&el));
    set_if_changed(ui.focus_in_osd, kb_focus);
    // Keyboard focus reveals the controls. A press reveals them from its own handler where that
    // is safe; a tap that focuses Skip or Up Next while they're hidden must not move them away.
    if kb_focus {
        ui.bump_osd(controller);
    }
}

pub(super) fn on_osd_focusout(ev: &FocusEvent, ui: UiState, controller: PlayerController) {
    let stays_kb_focus = ev
        .related_target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        .is_some_and(|el| {
            el.closest(OSD_CHROME_SELECTOR).ok().flatten().is_some()
                && element_is_focus_visible(&el)
        });
    if !stays_kb_focus {
        let was_pinned = ui.focus_in_osd.try_get_untracked().unwrap_or(false);
        set_if_changed(ui.focus_in_osd, false);
        // Re-arm the auto-hide that keyboard focus was holding off, or keep showing controls up a
        // little longer. Don't raise hidden ones: a tap on Skip or Up Next focuses the button, then
        // hands focus to the stage while the controls are still hidden (they follow on their own).
        if was_pinned || ui.chrome_visible_untracked(controller) {
            ui.bump_osd(controller);
        }
    }
}

fn after_pointer_action(ev: &MouseEvent, ui: UiState) {
    if ev.detail() > 0 {
        set_if_changed(ui.focus_in_osd, false);
        ui.focus_stage();
    }
}

/// Move keyboard focus to the dock's play button, or to the stage when that button is hidden
/// (compact layouts use the centre transport instead).
fn focus_play_button(ui: UiState) {
    match web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("mhp-btn-play"))
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
    {
        Some(btn) if is_rendered(&btn) => {
            let _ = btn.focus();
        }
        _ => ui.focus_stage(),
    }
}

#[component]
pub fn TopBar(controller: PlayerController, ui: UiState, visible: Memo<bool>) -> impl IntoView {
    let title = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().map(|i| i.item.title.clone()))
            .unwrap_or_default()
    });

    let subtitle = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().and_then(|i| format_item_subtitle(&i.item)))
    });
    let subtitle_parts = Memo::new(move |_| {
        controller.item.with(|item| {
            item.as_ref()
                .and_then(|i| format_item_subtitle_parts(&i.item))
        })
    });

    let chat_open = Memo::new(move |_| ui.active_panel.get() == Some(PlayerPanel::Chat));
    let is_live = move || controller.is_live.get();
    let has_non_live_item = move || !is_live() && controller.item.with(Option::is_some);
    let remote_item_id = Signal::derive(move || {
        controller
            .item
            .with(|opt| opt.as_ref().map(|i| i.item.id.clone()))
            .or_else(|| controller.requested_item_id.get())
            .unwrap_or_default()
    });
    let remote_start_ticks = Signal::derive(move || {
        (!controller.is_live.get())
            .then(|| secs_to_ticks(controller.position_secs.get()))
            .filter(|t| *t > 0)
    });
    let remote_item_title = Signal::derive(move || {
        controller
            .item
            .with(|opt| opt.as_ref().map(|i| i.item.title.clone()))
    });
    let on_before_handoff = Callback::new(move |()| {
        controller.pause();
    });
    let on_after_handoff = Callback::new(move |()| {
        ui.dismiss_modal_overlays_quietly();
        controller.stop_local_for_remote();
        ui.announce("Playing on TV");
    });

    view! {
        <header
            class="mh-player-top mh-player-chrome"
            class:mh-player-chrome--hidden=move || !visible.get()
            aria-label="Playback header"
            on:pointerdown=move |_ev: PointerEvent| {
                set_if_changed(ui.pointer_down_in_chrome, true);
                ui.bump_osd(controller);
            }
            on:focusin=move |ev: FocusEvent| on_osd_focusin(&ev, ui, controller)
            on:focusout=move |ev: FocusEvent| on_osd_focusout(&ev, ui, controller)
        >
            <div class="mh-player-top-left">
                <button
                    id="mhp-btn-back"
                    type="button"
                    class="mh-player-icon-btn"
                    aria-label="Back"
                    title="Back"
                    on:click=move |_| exit_watch(controller)
                >
                    <Icon name=IconName::ArrowLeft class="af-icon--lg" />
                </button>
                <div class="mh-player-heading">
                    <h1 class="mh-player-title" title=move || title.get()>{move || title.get()}</h1>
                    <Show when=move || subtitle.with(Option::is_some)>
                        <p
                            class="mh-player-subtitle"
                            title=move || subtitle.get().unwrap_or_default()
                        >
                            <span class="mh-player-subtitle-lead">
                                {move || subtitle_parts.get().map(|(lead, _)| lead).unwrap_or_default()}
                            </span>
                            {move || {
                                subtitle_parts
                                    .get()
                                    .and_then(|(_, code)| code)
                                    .map(|code| {
                                        view! {
                                            <span class="mh-player-subtitle-code">{format!(" · {code}")}</span>
                                        }
                                    })
                            }}
                        </p>
                    </Show>
                </div>
            </div>

            <div class="mh-player-top-actions">
                <Show when=has_non_live_item>
                    <button
                        id="mhp-btn-favorite"
                        type="button"
                        class=move || {
                            if controller.is_favorite.get() {
                                "mh-player-icon-btn mh-player-top-wide-only mh-player-fav-btn mh-player-fav-btn--active"
                            } else {
                                "mh-player-icon-btn mh-player-top-wide-only mh-player-fav-btn"
                            }
                        }
                        aria-label="Favorite"
                        aria-pressed=move || controller.is_favorite.get().to_string()
                        title=move || {
                            if controller.is_favorite.get() {
                                "Remove from favorites"
                            } else {
                                "Add to favorites"
                            }
                        }
                        aria-disabled=move || controller.favorite_busy.get().to_string()
                        on:click=move |ev: MouseEvent| {
                            controller.toggle_favorite();
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        {move || {
                            if controller.is_favorite.get() {
                                view! { <Icon name=IconName::Heart class="af-icon--filled" /> }.into_any()
                            } else {
                                view! { <Icon name=IconName::Heart /> }.into_any()
                            }
                        }}
                    </button>

                    <button
                        id="mhp-btn-played"
                        type="button"
                        class=move || {
                            if controller.is_played.get() {
                                "mh-player-icon-btn mh-player-top-wide-only mh-player-played-btn mh-player-played-btn--active"
                            } else {
                                "mh-player-icon-btn mh-player-top-wide-only mh-player-played-btn"
                            }
                        }
                        aria-label="Watched"
                        aria-pressed=move || controller.is_played.get().to_string()
                        title=move || {
                            if controller.is_played.get() {
                                "Watched — click to mark unwatched"
                            } else {
                                "Mark as watched"
                            }
                        }
                        aria-disabled=move || controller.played_busy.get().to_string()
                        on:click=move |ev: MouseEvent| {
                            controller.toggle_played();
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        {move || {
                            if controller.is_played.get() {
                                view! { <Icon name=IconName::CheckCircle /> }.into_any()
                            } else {
                                view! { <Icon name=IconName::Check /> }.into_any()
                            }
                        }}
                    </button>
                </Show>

                <Show when=move || !remote_item_id.get().is_empty()>
                    <PlayOnTvButton
                        item_id=remote_item_id
                        start_ticks=remote_start_ticks
                        item_title=remote_item_title
                        class="mh-player-bar-btn mh-remote-trigger"
                        on_before_handoff=on_before_handoff
                        on_after_handoff=on_after_handoff
                    />
                </Show>

                <crate::player::syncplay::SyncPlayTopButton />
                <button
                    id="mhp-btn-chat"
                    type="button"
                    class="mh-player-bar-btn"
                    class:mh-player-bar-btn--active=move || chat_open.get()
                    aria-label="Chat"
                    aria-expanded=move || bool_attr(chat_open.get())
                    aria-controls=move || chat_open.get().then_some("mhp-side-panel")
                    title="Chat"
                    on:click=move |ev: MouseEvent| {
                        ui.toggle_panel(PlayerPanel::Chat, "mhp-btn-chat", ev.detail() == 0, controller);
                    }
                >
                    <Icon name=IconName::MessageSquare />
                    <span class="mh-player-btn-text">"Chat"</span>
                </button>
                <button
                    id="mhp-btn-report"
                    type="button"
                    class="mh-player-bar-btn"
                    aria-label="Report a problem"
                    title="Report a problem"
                    on:click=move |_| crate::player::integrations::report_problem(controller)
                >
                    <Icon name=IconName::TriangleAlert />
                    <span class="mh-player-btn-text">"Report"</span>
                </button>
            </div>
        </header>
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NetBannerState {
    Offline,
    Reconnecting,
}

fn is_browser_online() -> bool {
    web_sys::window()
        .map(|w| w.navigator().on_line())
        .unwrap_or(true)
}

#[component]
pub fn CenterStageHud(
    controller: PlayerController,
    ui: UiState,
    visible: Memo<bool>,
) -> impl IntoView {
    let app_ctx = use_context::<crate::AppContext>();
    let browser_online = RwSignal::new(is_browser_online());
    let net_banner = RwSignal::new(Option::<NetBannerState>::None);
    let net_seq = StoredValue::new_local(Cell::new(0u64));
    let net_timer = StoredValue::new_local(Option::<Timeout>::None);
    let play_focus_timer = StoredValue::new_local(Option::<Timeout>::None);

    let offline_handle = window_event_listener(leptos::ev::offline, move |_| {
        set_if_changed(browser_online, false);
    });
    let online_handle = window_event_listener(leptos::ev::online, move |_| {
        set_if_changed(browser_online, true);
    });
    on_cleanup(move || {
        offline_handle.remove();
        online_handle.remove();
        let _ = net_timer.try_update_value(|slot| slot.take());
        let _ = play_focus_timer.try_update_value(|slot| slot.take());
    });

    // Debounced non-blocking network status pill while playback continues from buffer.
    Effect::new(move |_| {
        let online = browser_online.get();
        let (ws_connected, has_session) = match app_ctx {
            Some(ctx) => (ctx.ws_connected.get(), ctx.session.with(Option::is_some)),
            None => (true, false),
        };
        let desired = if !online {
            Some((NetBannerState::Offline, 1_500u32))
        } else if has_session && !ws_connected {
            Some((NetBannerState::Reconnecting, 3_000u32))
        } else {
            None
        };

        let seq = net_seq
            .try_with_value(|c| {
                let n = c.get().wrapping_add(1);
                c.set(n);
                n
            })
            .unwrap_or(0);
        let _ = net_timer.try_update_value(|slot| slot.take());

        match desired {
            None => {
                set_if_changed(net_banner, None);
            }
            Some((state, delay_ms)) => {
                if net_banner.with_untracked(Option::is_some) {
                    set_if_changed(net_banner, Some(state));
                } else {
                    let timer = Timeout::new(delay_ms, move || {
                        if net_seq.try_with_value(Cell::get) == Some(seq) {
                            set_if_changed(net_banner, Some(state));
                        }
                    });
                    let _ = net_timer.try_set_value(Some(timer));
                }
            }
        }
    });

    let show_net_banner = Memo::new(move |_| {
        if matches!(
            controller.status.get(),
            PlayerStatus::Error | PlayerStatus::Idle
        ) {
            return None;
        }
        net_banner.get()
    });

    let status_loading_label = Memo::new(move |_| match controller.status.get() {
        PlayerStatus::LoadingItem => Some("Loading details…"),
        PlayerStatus::Negotiating => Some("Starting playback…"),
        PlayerStatus::Loading => Some("Loading video…"),
        PlayerStatus::Buffering => Some("Buffering…"),
        _ => None,
    });

    // While loading or buffering the spinner takes the centre, so the row is taken out of the Tab
    // order (the keyboard shortcuts still work, and focus on it moves to the player); when the OSD
    // merely auto-hides it stays reachable, and focusing it reveals the OSD.
    let has_transport = Memo::new(move |_| {
        matches!(
            controller.status.get(),
            PlayerStatus::Playing | PlayerStatus::Paused
        )
    });

    let is_playing = Memo::new(move |_| controller.status.get() == PlayerStatus::Playing);
    let is_live = Memo::new(move |_| controller.is_live.get());

    // On mouse devices the centre Play hides while playing, so starting playback while it has
    // keyboard focus (Enter, Space, `k`, `n` or a media key) would drop focus to <body>. Once the
    // DOM has settled, hand focus to the dock's Play/Pause, as Go live does. Where the centre Play
    // stays shown (touch layouts), focus stays on it.
    Effect::new(move |was_playing: Option<bool>| {
        let playing = is_playing.get();
        let on_center_play = |el: &web_sys::Element| el.id() == CENTER_PLAY_ID;
        if was_playing == Some(false)
            && playing
            && active_element().is_some_and(|el| on_center_play(&el))
        {
            let timer = Timeout::new(0, move || {
                let stranded = focus_is_lost()
                    || active_element().is_some_and(|el| on_center_play(&el) && !is_rendered(&el));
                if stranded {
                    focus_play_button(ui);
                }
            });
            let _ = play_focus_timer.try_set_value(Some(timer));
        }
        playing
    });

    let past_restart_threshold =
        Memo::new(move |_| !is_live.get() && controller.position_secs.get() > 5.0);
    let has_prev_item = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| i.previous.is_some()))
    });
    let has_next_item = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| i.next.is_some()))
    });
    let has_prev = Memo::new(move |_| has_prev_item.get() || past_restart_threshold.get());
    let has_queue_nav = Memo::new(move |_| has_prev_item.get() || has_next_item.get());
    let skip_back_secs = Memo::new(move |_| controller.prefs.with(|p| p.skip_back_secs));
    let skip_forward_secs = Memo::new(move |_| controller.prefs.with(|p| p.skip_forward_secs));

    let center_hidden = Memo::new(move |_| {
        !has_transport.get()
            || !visible.get()
            || ui.active_menu.get().is_some()
            || ui.scrubbing.get()
    });

    view! {
        <div class="mh-player-center-layer">
            <div class="mh-player-status-stack">
                <Show when=move || controller.switching.get()>
                    <div class="mh-player-switching" role="status" aria-live="polite">
                        <span class="mh-spinner mh-player-spinner--sm" aria-hidden="true"></span>
                        <span>"Switching stream…"</span>
                    </div>
                </Show>

                {move || match show_net_banner.get() {
                    Some(NetBannerState::Offline) => Some(view! {
                        <div
                            class="mh-player-switching mh-player-network-pill"
                            data-offline="true"
                            role="status"
                            aria-live="polite"
                        >
                            <Icon name=IconName::TriangleAlert class="af-icon--sm mh-player-network-icon" />
                            <span>"You're offline"</span>
                        </div>
                    }.into_any()),
                    Some(NetBannerState::Reconnecting) => Some(view! {
                        <div
                            class="mh-player-switching mh-player-network-pill"
                            role="status"
                            aria-live="polite"
                        >
                            <span class="mh-spinner mh-player-spinner--sm" aria-hidden="true"></span>
                            <span>"Reconnecting…"</span>
                        </div>
                    }.into_any()),
                    None => None,
                }}
            </div>

            {move || {
                let fb = ui.seek_feedback.get()?;
                if fb.ripple {
                    let cls = match fb.side {
                        FeedbackSide::Left => "mh-player-ripple mh-player-ripple--left",
                        FeedbackSide::Right => "mh-player-ripple mh-player-ripple--right",
                        FeedbackSide::Center => "mh-player-ripple mh-player-ripple--center",
                    };
                    let icon = if fb.side == FeedbackSide::Left {
                        IconName::RotateCcw
                    } else {
                        IconName::RotateCw
                    };
                    Some(
                        view! {
                            <div class=cls aria-hidden="true" data-seq=fb.id>
                                <span class="mh-player-ripple-badge">
                                    <Icon name=icon class="af-icon--lg" />
                                    <span>{fb.label}</span>
                                </span>
                            </div>
                        }
                        .into_any(),
                    )
                } else {
                    let cls = match fb.side {
                        FeedbackSide::Left => "mh-player-feedback-chip mh-player-feedback-chip--left",
                        FeedbackSide::Right => "mh-player-feedback-chip mh-player-feedback-chip--right",
                        FeedbackSide::Center => "mh-player-feedback-chip mh-player-feedback-chip--center",
                    };
                    Some(
                        view! {
                            <div class=cls aria-hidden="true" data-seq=fb.id>
                                {fb.label}
                            </div>
                        }
                        .into_any(),
                    )
                }
            }}

            <Show when=move || status_loading_label.get().is_some()>
                <div class="mh-player-loader" role="status" aria-live="polite">
                    <span class="mh-player-spinner" aria-hidden="true"></span>
                    <span class="mh-player-loader-label">
                        {move || status_loading_label.get().unwrap_or_default()}
                    </span>
                </div>
            </Show>

            <div
                class="mh-player-center-row"
                class:mh-player-center-row--hidden=move || center_hidden.get()
                class:mh-player-center-row--inactive=move || !has_transport.get()
                on:pointerdown=move |_ev: PointerEvent| {
                    set_if_changed(ui.pointer_down_in_chrome, true);
                    ui.bump_osd(controller);
                }
                on:focusin=move |ev: FocusEvent| on_osd_focusin(&ev, ui, controller)
                on:focusout=move |ev: FocusEvent| on_osd_focusout(&ev, ui, controller)
            >
                <Show when=move || has_queue_nav.get()>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-mobile-ctrl"
                        disabled=move || !has_prev.get()
                        aria-label=move || {
                            if is_live.get() {
                                "Previous channel"
                            } else {
                                "Previous episode"
                            }
                        }
                        on:click=move |ev: MouseEvent| {
                            controller.play_previous();
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        <Icon name=IconName::SkipBack class="af-icon--lg" />
                    </button>
                </Show>

                <Show when=move || !is_live.get()>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-center-skip mh-player-mobile-ctrl"
                        aria-label=move || format!("Back {} seconds", skip_back_secs.get())
                        on:click=move |ev: MouseEvent| {
                            let s = i64::from(skip_back_secs.get_untracked());
                            controller.seek_by(-(s as f64));
                            ui.show_seek_delta(-s, false);
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        <Icon name=IconName::RotateCcw class="af-icon--sm" />
                        <span class="mh-player-skip-num" aria-hidden="true">
                            {move || skip_back_secs.get()}
                        </span>
                    </button>
                </Show>

                <button
                    id=CENTER_PLAY_ID
                    type="button"
                    class="mh-player-center-play"
                    data-playing=move || bool_attr(is_playing.get())
                    aria-label=move || if is_playing.get() { "Pause" } else { "Play" }
                    on:click=move |ev: MouseEvent| {
                        controller.toggle_play();
                        after_pointer_action(&ev, ui);
                        ui.bump_osd(controller);
                    }
                >
                    {move || {
                        if is_playing.get() {
                            view! { <Icon name=IconName::Pause class="mh-player-center-icon" /> }.into_any()
                        } else {
                            view! { <Icon name=IconName::Play class="mh-player-center-icon mh-player-center-icon--play" /> }.into_any()
                        }
                    }}
                </button>

                <Show when=move || !is_live.get()>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-center-skip mh-player-mobile-ctrl"
                        aria-label=move || format!("Forward {} seconds", skip_forward_secs.get())
                        on:click=move |ev: MouseEvent| {
                            let s = i64::from(skip_forward_secs.get_untracked());
                            controller.seek_by(s as f64);
                            ui.show_seek_delta(s, false);
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        <Icon name=IconName::RotateCw class="af-icon--sm" />
                        <span class="mh-player-skip-num" aria-hidden="true">
                            {move || skip_forward_secs.get()}
                        </span>
                    </button>
                </Show>

                <Show when=move || has_queue_nav.get()>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-mobile-ctrl"
                        disabled=move || !has_next_item.get()
                        aria-label=move || {
                            if is_live.get() {
                                "Next channel"
                            } else {
                                "Next episode"
                            }
                        }
                        on:click=move |ev: MouseEvent| {
                            controller.play_next();
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        <Icon name=IconName::SkipForward class="af-icon--lg" />
                    </button>
                </Show>
            </div>
        </div>
    }
}

#[component]
fn LiveProgramStrip(controller: PlayerController) -> impl IntoView {
    let now_ms = RwSignal::new(js_sys::Date::now());
    let ticker = StoredValue::new_local(Some(Interval::new(15_000, move || {
        let _ = now_ms.try_set(js_sys::Date::now());
    })));
    on_cleanup(move || {
        let _ = ticker.try_update_value(|slot| slot.take());
    });

    let has_live = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| i.live.is_some()))
    });

    let program_title = Memo::new(move |_| {
        controller
            .item
            .with(|item| {
                let live = item.as_ref()?.live.as_ref()?;
                Some(
                    live.program_title
                        .clone()
                        .unwrap_or_else(|| live.channel_name.clone()),
                )
            })
            .unwrap_or_default()
    });

    let live_bounds = Memo::new(move |_| -> Option<(f64, f64)> {
        controller.item.with(|item| {
            let live = item.as_ref()?.live.as_ref()?;
            let s = live
                .program_start
                .as_deref()
                .and_then(crate::api::iso_to_ms)?;
            let e = live
                .program_end
                .as_deref()
                .and_then(crate::api::iso_to_ms)?;
            Some((s, e))
        })
    });

    let window_label = Memo::new(move |_| -> Option<String> {
        let (s, e) = live_bounds.get()?;
        Some(format!(
            "{} – {}",
            format_locale_clock(s),
            format_locale_clock(e)
        ))
    });

    let remaining_label = Memo::new(move |_| -> Option<String> {
        let now = now_ms.get();
        let (s, e) = live_bounds.get()?;
        if !(now >= s && now < e) {
            return None;
        }
        controller.item.with(|item| {
            let live = item.as_ref()?.live.as_ref()?;
            live.program_end
                .as_deref()
                .and_then(crate::api::fmt_remaining_time)
                .filter(|r| r != "Ending soon")
                .map(|r| format!(" · {r}"))
        })
    });

    let next_program_label = Memo::new(move |_| -> Option<String> {
        controller.item.with(|item| {
            let live = item.as_ref()?.live.as_ref()?;
            live.next_program_title
                .as_ref()
                .map(|next| format!("Up next: {next}"))
        })
    });

    let live_ratio = Memo::new(move |_| -> Option<f64> {
        let (s, e) = live_bounds.get()?;
        progress_ratio(s, e, now_ms.get())
    });

    view! {
        <Show when=move || has_live.get()>
            <div class="mh-player-live-strip" aria-label="Current program">
                <div class="mh-player-live-meta">
                    <span class="mh-player-live-now">{move || program_title.get()}</span>
                    <span class="mh-player-live-times">
                        {move || window_label.get().unwrap_or_default()}
                        {move || remaining_label.get().unwrap_or_default()}
                    </span>
                    <Show when=move || next_program_label.with(Option::is_some)>
                        <span class="mh-player-live-next">
                            {move || next_program_label.get().unwrap_or_default()}
                        </span>
                    </Show>
                </div>
                <Show when=move || live_ratio.get().is_some()>
                    <div class="mh-player-live-track" aria-hidden="true">
                        <span
                            class="mh-player-live-fill"
                            style:transform=move || {
                                format!("scaleX({:.4})", live_ratio.get().unwrap_or(0.0))
                            }
                        ></span>
                    </div>
                </Show>
            </div>
        </Show>
    }
}

#[component]
pub fn BottomBar(controller: PlayerController, ui: UiState, visible: Memo<bool>) -> impl IntoView {
    let is_live = Memo::new(move |_| controller.is_live.get());
    let is_playing = Memo::new(move |_| {
        matches!(
            controller.status.get(),
            PlayerStatus::Playing | PlayerStatus::Buffering
        )
    });
    let has_transport = Memo::new(move |_| {
        matches!(
            controller.status.get(),
            PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
        )
    });
    let skip_back_secs = Memo::new(move |_| controller.prefs.with(|p| p.skip_back_secs));
    let skip_forward_secs = Memo::new(move |_| controller.prefs.with(|p| p.skip_forward_secs));

    let dur_whole_secs = Memo::new(move |_| {
        controller
            .duration_secs
            .get()
            .filter(|d| d.is_finite() && *d > 0.0)
            .map_or(0u64, |d| d.floor() as u64)
    });

    // Quantized whole-second display position (OSD-gated when hidden during playback).
    let last_pos_whole = StoredValue::new_local(Cell::new(0u64));
    let pos_whole_secs = Memo::new(move |_| {
        if !visible.get() && !ui.scrubbing.get() {
            return last_pos_whole.with_value(Cell::get);
        }
        let raw = ui
            .scrub_secs
            .get()
            .unwrap_or_else(|| controller.position_secs.get());
        let whole = if raw.is_finite() && raw > 0.0 {
            raw.floor() as u64
        } else {
            0
        };
        last_pos_whole.with_value(|c| c.set(whole));
        whole
    });

    let elapsed_text = Memo::new(move |_| format_time(pos_whole_secs.get() as f64));
    let secondary_time_text = Memo::new(move |_| {
        let dur = dur_whole_secs.get() as f64;
        match ui.time_mode.get() {
            TimeDisplayMode::Total => format_time(dur),
            TimeDisplayMode::Remaining => format_remaining(pos_whole_secs.get() as f64, dur),
        }
    });
    let next_time_mode_hint = move || match ui.time_mode.get() {
        TimeDisplayMode::Total => "switch to remaining time",
        TimeDisplayMode::Remaining => "switch to total duration",
    };

    let rate_centis = Memo::new(move |_| {
        let r = controller.playback_rate.get();
        if r.is_finite() && r >= 0.05 {
            (r * 100.0).round() as u32
        } else {
            100
        }
    });
    let show_rate_pill = Memo::new(move |_| !is_live.get() && rate_centis.get() != 100);
    let rate_chip_text = Memo::new(move |_| format_rate_chip(f64::from(rate_centis.get()) / 100.0));

    // Minute-aligned timer that runs ONLY while paused or buffering on VOD (and visible) —
    // zero timer churn while actively playing or on Live TV.
    let minute_tick = RwSignal::new(0u64);
    let minute_timer = StoredValue::new_local(Option::<Timeout>::None);
    let minute_timer_active = StoredValue::new_local(Cell::new(false));
    let needs_minute_timer = Memo::new(move |_| {
        !is_live.get()
            && visible.get()
            && matches!(
                controller.status.get(),
                PlayerStatus::Paused | PlayerStatus::Buffering
            )
    });
    Effect::new(move |_| {
        let active = needs_minute_timer.get();
        minute_timer_active.with_value(|c| c.set(active));
        let _ = minute_timer.try_update_value(|slot| slot.take());
        if active {
            schedule_next_minute_tick(minute_tick, minute_timer, minute_timer_active);
        }
    });
    on_cleanup(move || {
        let _ = minute_timer_active.try_with_value(|c| c.set(false));
        let _ = minute_timer.try_update_value(|slot| slot.take());
    });

    // Drift-free always-visible end-time clock with 2-second hysteresis during steady playback.
    // Preserves last value during OSD fade-out while dropping `pos_whole_secs` subscriptions.
    let end_anchor = StoredValue::new_local(Cell::new(Option::<(f64, u32, bool)>::None));
    let last_end_clock = StoredValue::new_local(RefCell::new(Option::<String>::None));
    let end_clock = Memo::new(move |_| -> Option<String> {
        if is_live.get() {
            end_anchor.with_value(|c| c.set(None));
            last_end_clock.with_value(|c| *c.borrow_mut() = None);
            return None;
        }
        if !visible.get() && !ui.scrubbing.get() {
            return last_end_clock.with_value(|c| c.borrow().clone());
        }
        let status = controller.status.get();
        if matches!(
            status,
            PlayerStatus::Ended | PlayerStatus::Idle | PlayerStatus::Error
        ) {
            end_anchor.with_value(|c| c.set(None));
            last_end_clock.with_value(|c| *c.borrow_mut() = None);
            return None;
        }
        let dur = dur_whole_secs.get();
        if dur == 0 {
            end_anchor.with_value(|c| c.set(None));
            last_end_clock.with_value(|c| *c.borrow_mut() = None);
            return None;
        }
        let pos = pos_whole_secs.get();
        let rc = rate_centis.get();
        let rate = f64::from(rc) / 100.0;
        let steady_playing = status == PlayerStatus::Playing && !ui.scrubbing.get();
        if !steady_playing {
            let _ = minute_tick.get();
        }
        let now = js_sys::Date::now();
        let raw_end = compute_end_epoch_ms(pos as f64, dur as f64, rate, now)?;
        let effective_end = end_anchor.with_value(|cell| {
            let prev = cell.get();
            let chosen = match prev {
                Some((anchored_ms, prev_rc, true))
                    if steady_playing
                        && prev_rc == rc
                        && (raw_end - anchored_ms).abs() < 2_000.0 =>
                {
                    anchored_ms
                }
                _ => raw_end,
            };
            cell.set(Some((chosen, rc, steady_playing)));
            chosen
        });
        let formatted = Some(format_locale_clock(effective_end));
        last_end_clock.with_value(|c| *c.borrow_mut() = formatted.clone());
        formatted
    });

    let ends_at_aria = Memo::new(move |_| {
        let Some(clock) = end_clock.get() else {
            return String::new();
        };
        if show_rate_pill.get() {
            format!(
                "Playback will end at {clock}, at {} speed",
                rate_chip_text.get()
            )
        } else {
            format!("Playback will end at {clock}")
        }
    });

    let volume_pct = Memo::new(move |_| {
        if controller.muted.get() {
            0u32
        } else {
            (controller.volume.get().clamp(0.0, 1.0) * 100.0).round() as u32
        }
    });

    let volume_icon = Memo::new(move |_| {
        let pct = volume_pct.get();
        if pct == 0 {
            IconName::VolumeX
        } else if pct < 50 {
            IconName::Volume1
        } else {
            IconName::Volume2
        }
    });

    let has_queue = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| !i.episodes.is_empty()))
    });
    let has_chapters = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| !i.chapters.is_empty()))
    });
    let can_manage_subtitles = Memo::new(move |_| {
        !is_live.get()
            && controller
                .item
                .with(|item| item.as_ref().is_some_and(|i| i.prefs.can_manage_subtitles))
    });
    let has_subtitles = Memo::new(move |_| {
        can_manage_subtitles.get()
            || controller
                .session
                .with(|s| s.as_ref().is_some_and(|x| !x.subtitle_tracks.is_empty()))
    });
    // The Audio menu only switches tracks, so a single track gets no button (as in jellyfin-web).
    let has_audio = Memo::new(move |_| {
        controller
            .session
            .with(|s| s.as_ref().is_some_and(|x| x.audio_tracks.len() > 1))
    });
    let has_content_toggles = Memo::new(move |_| {
        has_subtitles.get() || has_audio.get() || has_queue.get() || has_chapters.get()
    });

    let has_prev_item = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| i.previous.is_some()))
    });
    let has_next_item = Memo::new(move |_| {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| i.next.is_some()))
    });
    let prev_title = Memo::new(move |_| {
        controller.item.with(|item| {
            item.as_ref()
                .and_then(|i| i.previous.as_ref().map(|p| p.title.clone()))
        })
    });
    let next_title = Memo::new(move |_| {
        controller.item.with(|item| {
            item.as_ref()
                .and_then(|i| i.next.as_ref().map(|n| n.title.clone()))
        })
    });
    let past_restart_threshold =
        Memo::new(move |_| !is_live.get() && controller.position_secs.get() > 5.0);
    let has_prev_action = Memo::new(move |_| has_prev_item.get() || past_restart_threshold.get());
    let has_queue_arrows = Memo::new(move |_| has_prev_item.get() || has_next_item.get());

    let sleep_chip_label = move || {
        sleep_timer_chip_label(
            controller.sleep_timer_mode.get(),
            controller.sleep_timer_remaining_secs.get(),
        )
    };
    let cc_indicated = Memo::new(move |_| {
        controller.selected_subtitle.get().is_some()
            || controller.secondary_subtitle.get().is_some()
            || controller.subtitle_offset_secs.get().abs() >= 0.05
    });
    // Lit when something in the Settings menu differs from its default. The subtitle offset and
    // secondary subtitle live in the CC menu and light that button instead. Live TV's Settings
    // menu has no speed, repeat, skip-length, or segment rows, so those don't count there.
    let settings_modified = Memo::new(move |_| {
        let always_shown = controller.quality.get() != QualityPreference::Auto
            || controller.aspect.get() != AspectMode::Auto
            || controller.sleep_timer_mode.get() != SleepTimerMode::Off;
        if always_shown || is_live.get() {
            return always_shown;
        }
        let defaults = PlayerLocalPrefs::default();
        let prefs_modified = controller.prefs.with(|p| {
            p.skip_back_secs != defaults.skip_back_secs
                || p.skip_forward_secs != defaults.skip_forward_secs
                || p.segment_actions != defaults.segment_actions
        });
        rate_centis.get() != 100 || ui.repeat_one.get() || prefs_modified
    });

    let cc_open =
        Memo::new(move |_| matches!(ui.active_menu.get(), Some(PlayerMenu::Subtitles(_))));
    let audio_open = Memo::new(move |_| matches!(ui.active_menu.get(), Some(PlayerMenu::Audio)));
    let settings_open =
        Memo::new(move |_| matches!(ui.active_menu.get(), Some(PlayerMenu::Settings(_))));
    let episodes_open = Memo::new(move |_| {
        matches!(
            ui.active_panel.get(),
            Some(PlayerPanel::Episodes | PlayerPanel::Channels)
        )
    });
    let chapters_open = Memo::new(move |_| ui.active_panel.get() == Some(PlayerPanel::Chapters));

    view! {
        <div
            class="mh-player-bottom mh-player-chrome"
            class:mh-player-chrome--hidden=move || !visible.get()
            class:mh-player-chrome--inactive=move || !visible.get() && !has_transport.get()
            data-seek-preview=move || bool_attr(ui.seek_preview_active.get())
            role="group"
            aria-label="Playback controls"
            on:pointerdown=move |_ev: PointerEvent| {
                set_if_changed(ui.pointer_down_in_chrome, true);
                ui.bump_osd(controller);
            }
            on:focusin=move |ev: FocusEvent| on_osd_focusin(&ev, ui, controller)
            on:focusout=move |ev: FocusEvent| on_osd_focusout(&ev, ui, controller)
        >
            <Show
                when=move || is_live.get()
                fallback=move || {
                    view! {
                        <div class="mh-player-timeline">
                            <SeekBar controller=controller ui=ui visible=visible />
                            <div class="mh-player-time-mobile">
                                <span class="mh-player-time-val">{move || elapsed_text.get()}</span>
                                <span class="mh-player-time-center">
                                    <Show when=move || end_clock.with(Option::is_some)>
                                        <span
                                            class="mh-player-ends-at mh-player-ends-at--mobile"
                                            data-rate-adjusted=move || bool_attr(show_rate_pill.get())
                                            aria-label=move || ends_at_aria.get()
                                        >
                                            <span class="af-sr-only">{move || ends_at_aria.get()}</span>
                                            <span class="mh-player-ends-prefix mh-player-ends-prefix--full" aria-hidden="true">
                                                "Playback will end at "
                                            </span>
                                            <span class="mh-player-ends-prefix mh-player-ends-prefix--short" aria-hidden="true">
                                                "Ends at "
                                            </span>
                                            <span class="mh-player-ends-clock" aria-hidden="true">
                                                {move || end_clock.get().unwrap_or_default()}
                                            </span>
                                        </span>
                                    </Show>
                                    <Show when=move || show_rate_pill.get()>
                                        <button
                                            id="mhp-btn-rate-mobile"
                                            type="button"
                                            class="mh-player-rate-pill mh-player-rate-pill--mobile"
                                            aria-haspopup="dialog"
                                            aria-label=move || {
                                                format!("Playback speed {}", rate_chip_text.get())
                                            }
                                            on:click=move |ev: MouseEvent| {
                                                ui.toggle_menu(
                                                    PlayerMenu::Settings(SettingsView::Speed),
                                                    "mhp-btn-settings",
                                                    ev.detail() == 0,
                                                    controller,
                                                );
                                            }
                                        >
                                            {move || rate_chip_text.get()}
                                        </button>
                                    </Show>
                                    {move || {
                                        sleep_chip_label().map(|label| {
                                            let aria = format!("Sleep timer active: {label}");
                                            view! {
                                                <button
                                                    type="button"
                                                    class="mh-player-sleep-pill mh-player-sleep-pill--mobile"
                                                    aria-haspopup="dialog"
                                                    aria-expanded=move || {
                                                        matches!(
                                                            ui.active_menu.get(),
                                                            Some(PlayerMenu::Settings(SettingsView::SleepTimer))
                                                        )
                                                        .to_string()
                                                    }
                                                    aria-controls=move || {
                                                        matches!(
                                                            ui.active_menu.get(),
                                                            Some(PlayerMenu::Settings(SettingsView::SleepTimer))
                                                        )
                                                        .then_some("mhp-active-menu")
                                                    }
                                                    aria-label=aria
                                                    title="Sleep timer"
                                                    on:click=move |ev: MouseEvent| {
                                                        ui.toggle_menu(
                                                            PlayerMenu::Settings(SettingsView::SleepTimer),
                                                            "mhp-btn-settings",
                                                            ev.detail() == 0,
                                                            controller,
                                                        );
                                                    }
                                                >
                                                    <Icon name=IconName::Timer class="af-icon--sm" />
                                                    <span>{label}</span>
                                                </button>
                                            }
                                        })
                                    }}
                                </span>
                                <button
                                    type="button"
                                    class="mh-player-time-toggle-sm"
                                    aria-label=move || {
                                        format!("{}, {}", secondary_time_text.get(), next_time_mode_hint())
                                    }
                                    on:click=move |ev: MouseEvent| {
                                        ui.time_mode.update(|m| *m = m.next());
                                        after_pointer_action(&ev, ui);
                                        ui.bump_osd(controller);
                                    }
                                >
                                    {move || secondary_time_text.get()}
                                </button>
                            </div>
                        </div>
                    }
                }
            >
                <LiveProgramStrip controller=controller />
            </Show>

            <div
                class="mh-player-controls-row"
                class:mh-player-controls-row--live=move || is_live.get()
            >
                <div class="mh-player-controls-left">
                    <button
                        id="mhp-btn-play"
                        type="button"
                        class="mh-player-icon-btn mh-player-desktop-ctrl mh-player-play-btn"
                        aria-label=move || if is_playing.get() { "Pause" } else { "Play" }
                        title=move || if is_playing.get() { "Pause (Space)" } else { "Play (Space)" }
                        on:click=move |ev: MouseEvent| {
                            controller.toggle_play();
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        {move || {
                            if is_playing.get() {
                                view! { <Icon name=IconName::Pause class="af-icon--lg" /> }.into_any()
                            } else {
                                view! { <Icon name=IconName::Play class="af-icon--lg" /> }.into_any()
                            }
                        }}
                    </button>

                    <Show when=move || !is_live.get()>
                        <button
                            id="mhp-btn-skip-back"
                            type="button"
                            class="mh-player-icon-btn mh-player-skip-ctrl mh-player-desktop-ctrl"
                            aria-label=move || format!("Back {} seconds", skip_back_secs.get())
                            title=move || format!("Back {} s (J)", skip_back_secs.get())
                            on:click=move |ev: MouseEvent| {
                                let s = i64::from(skip_back_secs.get_untracked());
                                controller.seek_by(-(s as f64));
                                ui.show_seek_delta(-s, false);
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::RotateCcw />
                            <span class="mh-player-ctrl-sec" aria-hidden="true">
                                {move || skip_back_secs.get()}
                            </span>
                        </button>

                        <button
                            id="mhp-btn-skip-fwd"
                            type="button"
                            class="mh-player-icon-btn mh-player-skip-ctrl mh-player-desktop-ctrl"
                            aria-label=move || format!("Forward {} seconds", skip_forward_secs.get())
                            title=move || format!("Forward {} s (L)", skip_forward_secs.get())
                            on:click=move |ev: MouseEvent| {
                                let s = i64::from(skip_forward_secs.get_untracked());
                                controller.seek_by(s as f64);
                                ui.show_seek_delta(s, false);
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::RotateCw />
                            <span class="mh-player-ctrl-sec" aria-hidden="true">
                                {move || skip_forward_secs.get()}
                            </span>
                        </button>
                    </Show>

                    <Show when=move || has_queue_arrows.get()>
                        <button
                            id="mhp-btn-prev"
                            type="button"
                            class="mh-player-icon-btn mh-player-desktop-ctrl"
                            disabled=move || !has_prev_action.get()
                            aria-label=move || {
                                if is_live.get() {
                                    "Previous channel".to_string()
                                } else if let Some(t) = prev_title.get() {
                                    format!("Previous: {t}")
                                } else {
                                    "Restart from beginning".to_string()
                                }
                            }
                            title=move || {
                                if is_live.get() {
                                    "Previous channel (Shift+P)".to_string()
                                } else {
                                    prev_title.get().map_or_else(
                                        || "Restart (Shift+P)".to_string(),
                                        |t| format!("Previous: {t} (Shift+P)"),
                                    )
                                }
                            }
                            on:click=move |ev: MouseEvent| {
                                controller.play_previous();
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::SkipBack />
                        </button>

                        <button
                            id="mhp-btn-next"
                            type="button"
                            class="mh-player-icon-btn mh-player-desktop-ctrl"
                            disabled=move || !has_next_item.get()
                            aria-label=move || {
                                next_title.get().map_or_else(
                                    || "Next".to_string(),
                                    |t| {
                                        if is_live.get() {
                                            format!("Next channel: {t}")
                                        } else {
                                            format!("Next: {t}")
                                        }
                                    },
                                )
                            }
                            title=move || {
                                next_title.get().map_or_else(
                                    || "Next (N)".to_string(),
                                    |t| format!("Next: {t} (N)"),
                                )
                            }
                            on:click=move |ev: MouseEvent| {
                                controller.play_next();
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::SkipForward />
                        </button>
                    </Show>

                    <div class="mh-player-volume">
                        <button
                            id="mhp-btn-mute"
                            type="button"
                            class="mh-player-icon-btn"
                            aria-label=move || {
                                if volume_pct.get() == 0 { "Unmute" } else { "Mute" }
                            }
                            title=move || {
                                if volume_pct.get() == 0 { "Unmute (M)" } else { "Mute (M)" }
                            }
                            on:click=move |ev: MouseEvent| {
                                controller.toggle_mute();
                                let muted = controller.muted.get_untracked();
                                ui.announce(if muted { "Muted" } else { "Unmuted" });
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            {move || view! { <Icon name=volume_icon.get() /> }}
                        </button>
                        <div class="mh-player-vol-wrap">
                            <span class="mh-player-vol-track" aria-hidden="true">
                                <span
                                    class="mh-player-vol-fill"
                                    style:transform=move || {
                                        format!("scaleX({:.4})", f64::from(volume_pct.get()) / 100.0)
                                    }
                                ></span>
                            </span>
                            <span
                                class="mh-player-vol-thumb-rail"
                                aria-hidden="true"
                                style:transform=move || {
                                    format!("translate3d({}%, 0, 0)", volume_pct.get())
                                }
                            >
                                <span class="mh-player-vol-thumb"></span>
                            </span>
                            <input
                                id="mhp-vol-slider"
                                type="range"
                                class="mh-player-vol-input"
                                min="0"
                                max="100"
                                step="1"
                                aria-label="Volume"
                                aria-valuetext=move || format!("{}%", volume_pct.get())
                                prop:value=move || volume_pct.get().to_string()
                                on:input=move |ev| {
                                    if let Some(input) = ev
                                        .target()
                                        .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                                    {
                                        if let Ok(val) = input.value().parse::<f64>() {
                                            controller.set_volume(val / 100.0);
                                            ui.bump_osd(controller);
                                        }
                                    }
                                }
                            />
                        </div>
                    </div>

                    <Show
                        when=move || is_live.get()
                        fallback=move || {
                            view! {
                                <span
                                    class="mh-player-dock-sep mh-player-desktop-ctrl"
                                    aria-hidden="true"
                                ></span>
                                <button
                                    id="mhp-btn-time"
                                    type="button"
                                    class="mh-player-time-btn mh-player-desktop-ctrl"
                                    data-mode=move || ui.time_mode.get().attr()
                                    aria-label=move || {
                                        format!(
                                            "{} / {}, {}",
                                            elapsed_text.get(),
                                            secondary_time_text.get(),
                                            next_time_mode_hint()
                                        )
                                    }
                                    title="Toggle between total duration and remaining time"
                                    on:click=move |ev: MouseEvent| {
                                        ui.time_mode.update(|m| *m = m.next());
                                        after_pointer_action(&ev, ui);
                                        ui.bump_osd(controller);
                                    }
                                >
                                    <span class="mh-player-time-cur">{move || elapsed_text.get()}</span>
                                    <span class="mh-player-time-sep" aria-hidden="true">"/"</span>
                                    <span class="mh-player-time-total">
                                        {move || secondary_time_text.get()}
                                    </span>
                                </button>

                                <Show when=move || end_clock.with(Option::is_some)>
                                    <span
                                        class="mh-player-ends-at mh-player-desktop-ctrl"
                                        data-rate-adjusted=move || bool_attr(show_rate_pill.get())
                                        aria-label=move || ends_at_aria.get()
                                    >
                                        <span class="af-sr-only">{move || ends_at_aria.get()}</span>
                                        <span class="mh-player-ends-prefix mh-player-ends-prefix--full" aria-hidden="true">
                                            "Playback will end at "
                                        </span>
                                        <span class="mh-player-ends-prefix mh-player-ends-prefix--short" aria-hidden="true">
                                            "Ends at "
                                        </span>
                                        <span class="mh-player-ends-prefix mh-player-ends-prefix--tiny" aria-hidden="true">
                                            "Ends "
                                        </span>
                                        <span class="mh-player-ends-clock" aria-hidden="true">
                                            {move || end_clock.get().unwrap_or_default()}
                                        </span>
                                    </span>
                                </Show>

                                <Show when=move || show_rate_pill.get()>
                                    <button
                                        type="button"
                                        class="mh-player-rate-pill mh-player-desktop-ctrl"
                                        aria-haspopup="dialog"
                                        aria-label=move || {
                                            format!("Playback speed {}", rate_chip_text.get())
                                        }
                                        on:click=move |ev: MouseEvent| {
                                            ui.toggle_menu(
                                                PlayerMenu::Settings(SettingsView::Speed),
                                                "mhp-btn-settings",
                                                ev.detail() == 0,
                                                controller,
                                            );
                                        }
                                    >
                                        {move || rate_chip_text.get()}
                                    </button>
                                </Show>
                            }
                        }
                    >
                        {move || {
                            if controller.behind_live.get() {
                                view! {
                                    <button
                                        id="mhp-btn-go-live"
                                        type="button"
                                        class="mh-player-live-badge mh-player-live-badge--behind"
                                        aria-label="Jump to live"
                                        title="Jump to live"
                                        on:click=move |ev: MouseEvent| {
                                            controller.go_live();
                                            ui.show_feedback(FeedbackSide::Center, "Live", false);
                                            ui.announce("Jumped to live");
                                            if ev.detail() == 0 {
                                                // This button turns back into the static badge once
                                                // playback reaches live, which would drop keyboard
                                                // focus; hand it to the neighbouring play button.
                                                focus_play_button(ui);
                                            }
                                            after_pointer_action(&ev, ui);
                                            ui.bump_osd(controller);
                                        }
                                    >
                                        <span class="mh-player-live-dot" aria-hidden="true"></span>
                                        <span>"Go live"</span>
                                    </button>
                                }
                                .into_any()
                            } else {
                                view! {
                                    <span class="mh-player-live-badge" aria-label="Live broadcast">
                                        <span class="mh-player-live-dot" aria-hidden="true"></span>
                                        <span>"LIVE"</span>
                                    </span>
                                }
                                .into_any()
                            }
                        }}
                    </Show>
                </div>

                <div class="mh-player-controls-right">
                    {move || {
                        sleep_chip_label().map(|label| {
                            let aria = format!("Sleep timer active: {label}");
                            let cls = if is_live.get() {
                                "mh-player-sleep-pill"
                            } else {
                                "mh-player-sleep-pill mh-player-desktop-ctrl"
                            };
                            view! {
                                <button
                                    type="button"
                                    class=cls
                                    aria-haspopup="dialog"
                                    aria-expanded=move || {
                                        matches!(
                                            ui.active_menu.get(),
                                            Some(PlayerMenu::Settings(SettingsView::SleepTimer))
                                        )
                                        .to_string()
                                    }
                                    aria-controls=move || {
                                        matches!(
                                            ui.active_menu.get(),
                                            Some(PlayerMenu::Settings(SettingsView::SleepTimer))
                                        )
                                        .then_some("mhp-active-menu")
                                    }
                                    aria-label=aria
                                    title="Sleep timer"
                                    on:click=move |ev: MouseEvent| {
                                        ui.toggle_menu(
                                            PlayerMenu::Settings(SettingsView::SleepTimer),
                                            "mhp-btn-settings",
                                            ev.detail() == 0,
                                            controller,
                                        );
                                    }
                                >
                                    <Icon name=IconName::Timer class="af-icon--sm" />
                                    <span>{label}</span>
                                </button>
                            }
                        })
                    }}

                    <Show when=move || has_subtitles.get()>
                        <button
                            id="mhp-btn-cc"
                            type="button"
                            class="mh-player-icon-btn"
                            class:mh-player-icon-btn--open=move || cc_open.get()
                            class:mh-player-icon-btn--indicated=move || cc_indicated.get()
                            aria-label="Subtitles"
                            aria-haspopup="dialog"
                            aria-expanded=move || bool_attr(cc_open.get())
                            aria-controls=move || cc_open.get().then_some("mhp-active-menu")
                            title="Subtitles (C)"
                            on:click=move |ev: MouseEvent| {
                                ui.toggle_menu(
                                    PlayerMenu::Subtitles(SubtitlesView::Root),
                                    "mhp-btn-cc",
                                    ev.detail() == 0,
                                    controller,
                                );
                            }
                        >
                            <Icon name=IconName::Captions />
                        </button>
                    </Show>

                    <Show when=move || has_audio.get()>
                        <button
                            id="mhp-btn-audio"
                            type="button"
                            class="mh-player-icon-btn"
                            class:mh-player-icon-btn--open=move || audio_open.get()
                            aria-label="Audio track"
                            aria-haspopup="dialog"
                            aria-expanded=move || bool_attr(audio_open.get())
                            aria-controls=move || audio_open.get().then_some("mhp-active-menu")
                            title="Audio track (A)"
                            on:click=move |ev: MouseEvent| {
                                ui.toggle_menu(
                                    PlayerMenu::Audio,
                                    "mhp-btn-audio",
                                    ev.detail() == 0,
                                    controller,
                                );
                            }
                        >
                            <Icon name=IconName::AudioLines />
                        </button>
                    </Show>

                    <Show when=move || has_queue.get()>
                        <button
                            id="mhp-btn-episodes"
                            type="button"
                            class="mh-player-icon-btn"
                            class:mh-player-icon-btn--open=move || episodes_open.get()
                            aria-label=move || if is_live.get() { "Channels" } else { "Episodes" }
                            aria-expanded=move || bool_attr(episodes_open.get())
                            aria-controls=move || episodes_open.get().then_some("mhp-side-panel")
                            title=move || if is_live.get() { "Channel guide" } else { "Episodes" }
                            on:click=move |ev: MouseEvent| {
                                let panel = if is_live.get_untracked() {
                                    PlayerPanel::Channels
                                } else {
                                    PlayerPanel::Episodes
                                };
                                ui.toggle_panel(panel, "mhp-btn-episodes", ev.detail() == 0, controller);
                            }
                        >
                            {move || {
                                if is_live.get() {
                                    view! { <Icon name=IconName::Tv /> }.into_any()
                                } else {
                                    view! { <Icon name=IconName::ListVideo /> }.into_any()
                                }
                            }}
                        </button>
                    </Show>

                    <Show when=move || has_chapters.get()>
                        <button
                            id="mhp-btn-chapters"
                            type="button"
                            class="mh-player-icon-btn"
                            class:mh-player-icon-btn--open=move || chapters_open.get()
                            aria-label="Chapters"
                            aria-expanded=move || bool_attr(chapters_open.get())
                            aria-controls=move || chapters_open.get().then_some("mhp-side-panel")
                            title="Chapters"
                            on:click=move |ev: MouseEvent| {
                                ui.toggle_panel(
                                    PlayerPanel::Chapters,
                                    "mhp-btn-chapters",
                                    ev.detail() == 0,
                                    controller,
                                );
                            }
                        >
                            <Icon name=IconName::Bookmark />
                        </button>
                    </Show>

                    <Show when=move || has_content_toggles.get()>
                        <span
                            class="mh-player-dock-sep mh-player-desktop-ctrl"
                            aria-hidden="true"
                        ></span>
                    </Show>

                    <button
                        id="mhp-btn-settings"
                        type="button"
                        class="mh-player-icon-btn"
                        class:mh-player-icon-btn--open=move || settings_open.get()
                        class:mh-player-icon-btn--indicated=move || settings_modified.get()
                        aria-label="Settings"
                        aria-haspopup="dialog"
                        aria-expanded=move || bool_attr(settings_open.get())
                        aria-controls=move || settings_open.get().then_some("mhp-active-menu")
                        title="Settings"
                        on:click=move |ev: MouseEvent| {
                            ui.toggle_menu(
                                PlayerMenu::Settings(SettingsView::Root),
                                "mhp-btn-settings",
                                ev.detail() == 0,
                                controller,
                            );
                        }
                    >
                        <Icon name=IconName::Settings />
                    </button>

                    <Show when=move || controller.pip_supported.get()>
                        <button
                            id="mhp-btn-pip"
                            type="button"
                            class="mh-player-icon-btn mh-player-pip-btn"
                            class:mh-player-icon-btn--indicated=move || controller.pip.get()
                            aria-label=move || {
                                if controller.pip.get() {
                                    "Exit Picture in Picture"
                                } else {
                                    "Picture in Picture"
                                }
                            }
                            aria-pressed=move || bool_attr(controller.pip.get())
                            title="Picture in Picture (P)"
                            on:click=move |ev: MouseEvent| {
                                controller.toggle_pip();
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::PictureInPicture2 />
                        </button>
                    </Show>

                    <Show when=move || controller.airplay_available.get()>
                        <button
                            id="mhp-btn-airplay"
                            type="button"
                            class="mh-player-icon-btn mh-player-airplay-btn"
                            aria-label="AirPlay"
                            title="AirPlay"
                            on:click=move |ev: MouseEvent| {
                                controller.show_airplay_picker();
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::Airplay />
                        </button>
                    </Show>

                    <button
                        id="mhp-btn-fullscreen"
                        type="button"
                        class="mh-player-icon-btn"
                        aria-label=move || {
                            if controller.fullscreen.get() {
                                "Exit fullscreen"
                            } else {
                                "Enter fullscreen"
                            }
                        }
                        title=move || {
                            if controller.fullscreen.get() {
                                "Exit fullscreen (F)"
                            } else {
                                "Fullscreen (F)"
                            }
                        }
                        on:click=move |ev: MouseEvent| {
                            controller.toggle_fullscreen();
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        {move || {
                            if controller.fullscreen.get() {
                                view! { <Icon name=IconName::Minimize2 /> }.into_any()
                            } else {
                                view! { <Icon name=IconName::Maximize2 /> }.into_any()
                            }
                        }}
                    </button>
                </div>
            </div>
        </div>
    }
}
