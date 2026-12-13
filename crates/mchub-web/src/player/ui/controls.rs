//! Top bar, center playback/feedback HUD, and bottom transport dock.

use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use mchub_models::secs_to_ticks;
use wasm_bindgen::JsCast;
use web_sys::{FocusEvent, HtmlInputElement, MouseEvent, PointerEvent};

use crate::icons::{Icon, IconName};
use crate::player::{
    AspectMode, PlayerController, PlayerLocalPrefs, PlayerStatus, QualityPreference,
    SleepTimerMode, UpNextReason,
};
use crate::remote::PlayOnTvButton;

use super::format::{
    format_ends_at, format_rate_chip, format_remaining, format_time, progress_ratio,
    sleep_timer_chip_label,
};
use super::seek_bar::SeekBar;
use super::state::{
    active_element, element_is_focus_visible, exit_watch, focus_is_lost, is_rendered, FeedbackSide,
    PlayerMenu, PlayerPanel, SettingsView, SubtitlesView, TimeDisplayMode, UiState,
};

const OSD_CHROME_SELECTOR: &str =
    ".mh-player-chrome, .mh-player-center-row, .mh-player-stats, .mh-player-corner-stack";

const CENTER_PLAY_ID: &str = "mhp-btn-center-play";

pub(super) fn on_osd_focusin(ev: &FocusEvent, ui: UiState, controller: PlayerController) {
    let kb_focus = ev
        .target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        .is_some_and(|el| element_is_focus_visible(&el));
    ui.focus_in_osd.set(kb_focus);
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
        ui.focus_in_osd.set(false);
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
        ui.focus_in_osd.set(false);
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
pub fn TopBar(controller: PlayerController, ui: UiState, visible: Signal<bool>) -> impl IntoView {
    let title = move || {
        controller
            .item
            .with(|item| item.as_ref().map(|i| i.item.title.clone()))
            .unwrap_or_default()
    };

    let subtitle = move || {
        controller.item.with(|item| {
            let item = item.as_ref()?;
            let sub = item
                .item
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(ch) = item
                .item
                .channel_number
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                return Some(match sub {
                    Some(s) => format!("Ch {ch} · {s}"),
                    None => format!("Channel {ch}"),
                });
            }
            sub.map(str::to_string)
        })
    };

    let chat_open = move || ui.active_panel.get() == Some(PlayerPanel::Chat);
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
            class=move || {
                if visible.get() {
                    "mh-player-top mh-player-chrome"
                } else {
                    "mh-player-top mh-player-chrome mh-player-chrome--hidden"
                }
            }
            aria-label="Playback header"
            on:pointerdown=move |_ev: PointerEvent| {
                ui.pointer_down_in_chrome.set(true);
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
                    <h1 class="mh-player-title" title=title>{title}</h1>
                    {move || {
                        subtitle().map(|sub| {
                            let sub_attr = sub.clone();
                            view! { <p class="mh-player-subtitle" title=sub_attr>{sub}</p> }
                        })
                    }}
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
                    class=move || {
                        if chat_open() {
                            "mh-player-bar-btn mh-player-bar-btn--active"
                        } else {
                            "mh-player-bar-btn"
                        }
                    }
                    aria-label="Chat"
                    aria-expanded=move || chat_open().to_string()
                    aria-controls=move || chat_open().then_some("mhp-side-panel")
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
    visible: Signal<bool>,
) -> impl IntoView {
    let app_ctx = use_context::<crate::AppContext>();
    let browser_online = RwSignal::new(is_browser_online());
    let net_banner = RwSignal::new(Option::<NetBannerState>::None);
    let net_seq = RwSignal::new(0u64);
    let net_timer = StoredValue::new_local(Option::<Timeout>::None);
    let play_focus_timer = StoredValue::new_local(Option::<Timeout>::None);

    let offline_handle = window_event_listener(leptos::ev::offline, move |_| {
        let _ = browser_online.try_set(false);
    });
    let online_handle = window_event_listener(leptos::ev::online, move |_| {
        let _ = browser_online.try_set(true);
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

        let seq = net_seq.get_untracked().wrapping_add(1);
        net_seq.set(seq);
        let _ = net_timer.try_update_value(|slot| slot.take());

        match desired {
            None => {
                net_banner.set(None);
            }
            Some((state, delay_ms)) => {
                if net_banner.with_untracked(Option::is_some) {
                    net_banner.set(Some(state));
                } else {
                    let timer = Timeout::new(delay_ms, move || {
                        if net_seq.try_get_untracked() == Some(seq) {
                            let _ = net_banner.try_set(Some(state));
                        }
                    });
                    let _ = net_timer.try_set_value(Some(timer));
                }
            }
        }
    });

    let show_net_banner = move || {
        if matches!(
            controller.status.get(),
            PlayerStatus::Error | PlayerStatus::Idle
        ) {
            return None;
        }
        net_banner.get()
    };

    let status_loading_label = move || match controller.status.get() {
        PlayerStatus::LoadingItem => Some("Loading details…"),
        PlayerStatus::Negotiating => Some("Starting playback…"),
        PlayerStatus::Loading => Some("Loading video…"),
        PlayerStatus::Buffering => Some("Buffering…"),
        _ => None,
    };

    // While loading or buffering the spinner takes the centre, so the row is taken out of the Tab
    // order (the keyboard shortcuts still work, and focus on it moves to the player); when the OSD
    // merely auto-hides it stays reachable, and focusing it reveals the OSD.
    let has_transport = move || {
        matches!(
            controller.status.get(),
            PlayerStatus::Playing | PlayerStatus::Paused
        )
    };

    let is_playing = move || controller.status.get() == PlayerStatus::Playing;
    let is_live = move || controller.is_live.get();

    // On mouse devices the centre Play hides while playing, so starting playback while it has
    // keyboard focus (Enter, Space, `k`, `n` or a media key) would drop focus to <body>. Once the
    // DOM has settled, hand focus to the dock's Play/Pause, as Go live does. Where the centre Play
    // stays shown (touch layouts), focus stays on it.
    Effect::new(move |was_playing: Option<bool>| {
        let playing = is_playing();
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

    let has_prev = move || {
        controller.item.with(|item| {
            item.as_ref().is_some_and(|i| {
                i.previous.is_some()
                    || (!controller.is_live.get() && controller.position_secs.get() > 5.0)
            })
        })
    };
    let has_next = move || {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| i.next.is_some()))
    };
    let has_queue_nav = move || {
        controller.item.with(|item| {
            item.as_ref()
                .is_some_and(|i| i.previous.is_some() || i.next.is_some())
        })
    };
    let skip_back_secs = move || controller.prefs.get().skip_back_secs;
    let skip_forward_secs = move || controller.prefs.get().skip_forward_secs;

    let up_next_visible = move || {
        !ui.repeat_one.get()
            && ui.active_menu.get().is_none()
            && controller.status.get() != PlayerStatus::Ended
            && controller.up_next.with(|u| {
                u.as_ref()
                    .is_some_and(|st| st.reason != UpNextReason::Ended)
            })
    };

    view! {
        <div
            class="mh-player-center-layer"
            data-has-panel=move || ui.active_panel.get().is_some().to_string()
            data-has-upnext=move || up_next_visible().to_string()
        >
            <div class="mh-player-status-stack">
                <Show when=move || controller.switching.get()>
                    <div class="mh-player-switching" role="status" aria-live="polite">
                        <span class="mh-spinner mh-player-spinner--sm" aria-hidden="true"></span>
                        <span>"Switching stream…"</span>
                    </div>
                </Show>

                {move || match show_net_banner() {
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

            {move || {
                status_loading_label().map(|label| {
                    view! {
                        <div class="mh-player-loader" role="status" aria-live="polite">
                            <span class="mh-player-spinner" aria-hidden="true"></span>
                            <span class="mh-player-loader-label">{label}</span>
                        </div>
                    }
                })
            }}

            <div
                class=move || match (has_transport(), visible.get()) {
                    (true, true) => "mh-player-center-row",
                    (true, false) => "mh-player-center-row mh-player-center-row--hidden",
                    (false, _) => {
                        "mh-player-center-row mh-player-center-row--hidden mh-player-center-row--inactive"
                    }
                }
                on:pointerdown=move |_ev: PointerEvent| {
                    ui.pointer_down_in_chrome.set(true);
                    ui.bump_osd(controller);
                }
                on:focusin=move |ev: FocusEvent| on_osd_focusin(&ev, ui, controller)
                on:focusout=move |ev: FocusEvent| on_osd_focusout(&ev, ui, controller)
            >
                <Show when=has_queue_nav>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-mobile-ctrl"
                        disabled=move || !has_prev()
                        aria-label=move || {
                            if is_live() {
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

                <Show when=move || !is_live()>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-center-skip mh-player-mobile-ctrl"
                        aria-label=move || format!("Back {} seconds", skip_back_secs())
                        on:click=move |ev: MouseEvent| {
                            let s = i64::from(skip_back_secs());
                            controller.seek_by(-(s as f64));
                            ui.show_seek_delta(-s, false);
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        <Icon name=IconName::RotateCcw class="af-icon--lg" />
                        <span class="mh-player-skip-num" aria-hidden="true">{skip_back_secs}</span>
                    </button>
                </Show>

                <button
                    id=CENTER_PLAY_ID
                    type="button"
                    class="mh-player-center-play"
                    data-playing=move || is_playing().to_string()
                    aria-label=move || if is_playing() { "Pause" } else { "Play" }
                    on:click=move |ev: MouseEvent| {
                        controller.toggle_play();
                        after_pointer_action(&ev, ui);
                        ui.bump_osd(controller);
                    }
                >
                    {move || {
                        if is_playing() {
                            view! { <Icon name=IconName::Pause class="mh-player-center-icon" /> }.into_any()
                        } else {
                            view! { <Icon name=IconName::Play class="mh-player-center-icon mh-player-center-icon--play" /> }.into_any()
                        }
                    }}
                </button>

                <Show when=move || !is_live()>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-center-skip mh-player-mobile-ctrl"
                        aria-label=move || format!("Forward {} seconds", skip_forward_secs())
                        on:click=move |ev: MouseEvent| {
                            let s = i64::from(skip_forward_secs());
                            controller.seek_by(s as f64);
                            ui.show_seek_delta(s, false);
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        <Icon name=IconName::RotateCw class="af-icon--lg" />
                        <span class="mh-player-skip-num" aria-hidden="true">{skip_forward_secs}</span>
                    </button>
                </Show>

                <Show when=has_queue_nav>
                    <button
                        type="button"
                        class="mh-player-center-sub mh-player-mobile-ctrl"
                        disabled=move || !has_next()
                        aria-label=move || {
                            if is_live() {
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

    view! {
        {move || {
            let live = controller.item.with(|item| item.as_ref().and_then(|i| i.live.clone()))?;
            let start_label = live.program_start.as_deref().map(crate::api::fmt_short_time);
            let end_label = live.program_end.as_deref().map(crate::api::fmt_short_time);
            let window_label = match (start_label, end_label) {
                (Some(s), Some(e)) if s != "—" && e != "—" => Some(format!("{s} – {e}")),
                _ => None,
            };
            let now = now_ms.get();
            let bounds = live
                .program_start
                .as_deref()
                .and_then(crate::api::iso_to_ms)
                .zip(live.program_end.as_deref().and_then(crate::api::iso_to_ms));
            let pct = bounds
                .and_then(|(s, e)| progress_ratio(s, e, now))
                .map(|r| (r * 100.0).clamp(0.0, 100.0));
            let in_window = bounds.is_some_and(|(s, e)| now >= s && now < e);
            let remaining = in_window
                .then(|| {
                    live.program_end
                        .as_deref()
                        .and_then(crate::api::fmt_remaining_time)
                        .filter(|r| r != "Ending soon")
                })
                .flatten();

            Some(view! {
                <div class="mh-player-live-strip" aria-label="Current program">
                    <div class="mh-player-live-meta">
                        <span class="mh-player-live-now">
                            {live.program_title.unwrap_or_else(|| live.channel_name.clone())}
                        </span>
                        <span class="mh-player-live-times">
                            {window_label}
                            {remaining.map(|r| format!(" · {r}"))}
                        </span>
                        {live.next_program_title.map(|next| {
                            view! {
                                <span class="mh-player-live-next">
                                    {format!("Up next: {next}")}
                                </span>
                            }
                        })}
                    </div>
                    {pct.map(|width_pct| {
                        view! {
                            <div class="mh-player-live-track" aria-hidden="true">
                                <span
                                    class="mh-player-live-fill"
                                    style:width=format!("{width_pct:.2}%")
                                ></span>
                            </div>
                        }
                    })}
                </div>
            })
        }}
    }
}

#[component]
pub fn BottomBar(
    controller: PlayerController,
    ui: UiState,
    visible: Signal<bool>,
) -> impl IntoView {
    let clock_ms = RwSignal::new(js_sys::Date::now());
    let clock_ticker = StoredValue::new_local(Some(Interval::new(15_000, move || {
        let _ = clock_ms.try_set(js_sys::Date::now());
    })));
    on_cleanup(move || {
        let _ = clock_ticker.try_update_value(|slot| slot.take());
    });

    let is_live = move || controller.is_live.get();
    let is_playing = move || {
        matches!(
            controller.status.get(),
            PlayerStatus::Playing | PlayerStatus::Buffering
        )
    };
    let skip_back_secs = move || controller.prefs.get().skip_back_secs;
    let skip_forward_secs = move || controller.prefs.get().skip_forward_secs;

    let display_pos = move || {
        ui.scrub_secs
            .get()
            .unwrap_or_else(|| controller.position_secs.get())
    };
    let elapsed_text = move || format_time(display_pos());
    let secondary_time_text = move || {
        let dur = controller.duration_secs.get().unwrap_or(0.0);
        match ui.time_mode.get() {
            TimeDisplayMode::Total => format_time(dur),
            TimeDisplayMode::Remaining => format_remaining(display_pos(), dur),
            TimeDisplayMode::EndsAt => format_ends_at(
                display_pos(),
                dur,
                controller.playback_rate.get(),
                clock_ms.get(),
            ),
        }
    };
    let next_time_mode_hint = move || match ui.time_mode.get() {
        TimeDisplayMode::Total => "switch to remaining time",
        TimeDisplayMode::Remaining => "switch to ends-at time",
        TimeDisplayMode::EndsAt => "switch to total duration",
    };

    let effective_volume_pct = move || {
        if controller.muted.get() {
            0u32
        } else {
            (controller.volume.get().clamp(0.0, 1.0) * 100.0).round() as u32
        }
    };

    let has_queue = move || {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| !i.episodes.is_empty()))
    };
    let has_chapters = move || {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| !i.chapters.is_empty()))
    };
    let can_manage_subtitles = move || {
        !is_live()
            && controller
                .item
                .with(|item| item.as_ref().is_some_and(|i| i.prefs.can_manage_subtitles))
    };
    let has_subtitles = move || {
        can_manage_subtitles()
            || controller
                .session
                .with(|s| s.as_ref().is_some_and(|x| !x.subtitle_tracks.is_empty()))
    };
    // The Audio menu only switches tracks, so a single track gets no button (as in jellyfin-web).
    let has_audio = move || {
        controller
            .session
            .with(|s| s.as_ref().is_some_and(|x| x.audio_tracks.len() > 1))
    };
    let prev_info = move || {
        controller.item.with(|item| {
            item.as_ref()
                .and_then(|i| i.previous.as_ref().map(|p| p.title.clone()))
        })
    };
    let next_info = move || {
        controller.item.with(|item| {
            item.as_ref()
                .and_then(|i| i.next.as_ref().map(|n| n.title.clone()))
        })
    };
    let has_prev_action =
        move || prev_info().is_some() || (!is_live() && controller.position_secs.get() > 5.0);
    let has_queue_arrows = move || prev_info().is_some() || next_info().is_some();

    let show_rate_pill = move || !is_live() && (controller.playback_rate.get() - 1.0).abs() >= 0.01;
    let sleep_chip_label = move || {
        sleep_timer_chip_label(
            controller.sleep_timer_mode.get(),
            controller.sleep_timer_remaining_secs.get(),
        )
    };
    let cc_indicated = move || {
        controller.selected_subtitle.get().is_some()
            || controller.secondary_subtitle.get().is_some()
            || controller.subtitle_offset_secs.get().abs() >= 0.05
    };
    // Lit when something in the Settings menu differs from its default. The subtitle offset and
    // secondary subtitle live in the CC menu and light that button instead. Live TV's Settings
    // menu has no speed, repeat, skip-length, or segment rows, so those don't count there.
    let settings_modified = move || {
        let always_shown = controller.quality.get() != QualityPreference::Auto
            || controller.aspect.get() != AspectMode::Auto
            || controller.sleep_timer_mode.get() != SleepTimerMode::Off;
        if always_shown || is_live() {
            return always_shown;
        }
        let defaults = PlayerLocalPrefs::default();
        let prefs_modified = controller.prefs.with(|p| {
            p.skip_back_secs != defaults.skip_back_secs
                || p.skip_forward_secs != defaults.skip_forward_secs
                || p.segment_actions != defaults.segment_actions
        });
        (controller.playback_rate.get() - 1.0).abs() >= 0.01
            || ui.repeat_one.get()
            || prefs_modified
    };

    let cc_open = move || matches!(ui.active_menu.get(), Some(PlayerMenu::Subtitles(_)));
    let audio_open = move || matches!(ui.active_menu.get(), Some(PlayerMenu::Audio));
    let settings_open = move || matches!(ui.active_menu.get(), Some(PlayerMenu::Settings(_)));
    let episodes_open = move || {
        matches!(
            ui.active_panel.get(),
            Some(PlayerPanel::Episodes | PlayerPanel::Channels)
        )
    };
    let chapters_open = move || ui.active_panel.get() == Some(PlayerPanel::Chapters);

    // While a video loads (or a card owns the stage) the dock has no transport to reveal, so its
    // faded-out controls also leave the Tab order.
    let has_transport = move || {
        matches!(
            controller.status.get(),
            PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
        )
    };

    view! {
        <div
            class=move || match (visible.get(), has_transport()) {
                (true, _) => "mh-player-bottom mh-player-chrome",
                (false, true) => "mh-player-bottom mh-player-chrome mh-player-chrome--hidden",
                (false, false) => {
                    "mh-player-bottom mh-player-chrome mh-player-chrome--hidden mh-player-chrome--inactive"
                }
            }
            role="group"
            aria-label="Playback controls"
            on:pointerdown=move |_ev: PointerEvent| {
                ui.pointer_down_in_chrome.set(true);
                ui.bump_osd(controller);
            }
            on:focusin=move |ev: FocusEvent| on_osd_focusin(&ev, ui, controller)
            on:focusout=move |ev: FocusEvent| on_osd_focusout(&ev, ui, controller)
        >
            {move || {
                if is_live() {
                    view! { <LiveProgramStrip controller=controller /> }.into_any()
                } else {
                    view! {
                        <div class="mh-player-timeline">
                            <SeekBar controller=controller ui=ui />
                            <div class="mh-player-time-mobile">
                                <span class="mh-player-time-val">{elapsed_text}</span>
                                <Show when=show_rate_pill>
                                    <button
                                        id="mhp-btn-rate-mobile"
                                        type="button"
                                        class="mh-player-rate-pill mh-player-rate-pill--mobile"
                                        aria-haspopup="dialog"
                                        aria-label=move || {
                                            format!(
                                                "Playback speed {}",
                                                format_rate_chip(controller.playback_rate.get())
                                            )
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
                                        {move || format_rate_chip(controller.playback_rate.get())}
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
                                <button
                                    type="button"
                                    class="mh-player-time-toggle-sm"
                                    aria-label=move || {
                                        format!("{}, {}", secondary_time_text(), next_time_mode_hint())
                                    }
                                    on:click=move |ev: MouseEvent| {
                                        ui.time_mode.update(|m| *m = m.next());
                                        clock_ms.set(js_sys::Date::now());
                                        after_pointer_action(&ev, ui);
                                        ui.bump_osd(controller);
                                    }
                                >
                                    {secondary_time_text}
                                </button>
                            </div>
                        </div>
                    }
                    .into_any()
                }
            }}

            <div class=move || {
                if is_live() {
                    "mh-player-controls-row mh-player-controls-row--live"
                } else {
                    "mh-player-controls-row"
                }
            }>
                <div class="mh-player-controls-left">
                    <button
                        id="mhp-btn-play"
                        type="button"
                        class="mh-player-icon-btn mh-player-desktop-ctrl mh-player-play-btn"
                        aria-label=move || if is_playing() { "Pause" } else { "Play" }
                        title=move || if is_playing() { "Pause (Space)" } else { "Play (Space)" }
                        on:click=move |ev: MouseEvent| {
                            controller.toggle_play();
                            after_pointer_action(&ev, ui);
                            ui.bump_osd(controller);
                        }
                    >
                        {move || {
                            if is_playing() {
                                view! { <Icon name=IconName::Pause class="af-icon--lg" /> }.into_any()
                            } else {
                                view! { <Icon name=IconName::Play class="af-icon--lg" /> }.into_any()
                            }
                        }}
                    </button>

                    <Show when=move || !is_live()>
                        <button
                            id="mhp-btn-skip-back"
                            type="button"
                            class="mh-player-icon-btn mh-player-skip-ctrl mh-player-desktop-ctrl"
                            aria-label=move || format!("Back {} seconds", skip_back_secs())
                            title=move || format!("Back {} s (J)", skip_back_secs())
                            on:click=move |ev: MouseEvent| {
                                let s = i64::from(skip_back_secs());
                                controller.seek_by(-(s as f64));
                                ui.show_seek_delta(-s, false);
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::RotateCcw />
                            <span class="mh-player-ctrl-sec" aria-hidden="true">{skip_back_secs}</span>
                        </button>

                        <button
                            id="mhp-btn-skip-fwd"
                            type="button"
                            class="mh-player-icon-btn mh-player-skip-ctrl mh-player-desktop-ctrl"
                            aria-label=move || format!("Forward {} seconds", skip_forward_secs())
                            title=move || format!("Forward {} s (L)", skip_forward_secs())
                            on:click=move |ev: MouseEvent| {
                                let s = i64::from(skip_forward_secs());
                                controller.seek_by(s as f64);
                                ui.show_seek_delta(s, false);
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            <Icon name=IconName::RotateCw />
                            <span class="mh-player-ctrl-sec" aria-hidden="true">{skip_forward_secs}</span>
                        </button>
                    </Show>

                    <Show when=has_queue_arrows>
                        <button
                            id="mhp-btn-prev"
                            type="button"
                            class="mh-player-icon-btn mh-player-desktop-ctrl"
                            disabled=move || !has_prev_action()
                            aria-label=move || {
                                if is_live() {
                                    "Previous channel".to_string()
                                } else if let Some(t) = prev_info() {
                                    format!("Previous: {t}")
                                } else {
                                    "Restart from beginning".to_string()
                                }
                            }
                            title=move || {
                                if is_live() {
                                    "Previous channel (Shift+P)".to_string()
                                } else {
                                    prev_info().map_or_else(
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
                            disabled=move || next_info().is_none()
                            aria-label=move || {
                                next_info().map_or_else(
                                    || "Next".to_string(),
                                    |t| {
                                        if is_live() {
                                            format!("Next channel: {t}")
                                        } else {
                                            format!("Next: {t}")
                                        }
                                    },
                                )
                            }
                            title=move || {
                                next_info().map_or_else(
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
                                if effective_volume_pct() == 0 {
                                    "Unmute"
                                } else {
                                    "Mute"
                                }
                            }
                            title=move || {
                                if effective_volume_pct() == 0 {
                                    "Unmute (M)"
                                } else {
                                    "Mute (M)"
                                }
                            }
                            on:click=move |ev: MouseEvent| {
                                controller.toggle_mute();
                                let muted = controller.muted.get_untracked();
                                ui.announce(if muted { "Muted" } else { "Unmuted" });
                                after_pointer_action(&ev, ui);
                                ui.bump_osd(controller);
                            }
                        >
                            {move || {
                                let pct = effective_volume_pct();
                                let icon = if pct == 0 {
                                    IconName::VolumeX
                                } else if pct < 50 {
                                    IconName::Volume1
                                } else {
                                    IconName::Volume2
                                };
                                view! { <Icon name=icon /> }
                            }}
                        </button>
                        <div class="mh-player-vol-wrap">
                            <span class="mh-player-vol-track" aria-hidden="true">
                                <span
                                    class="mh-player-vol-fill"
                                    style:width=move || format!("{}%", effective_volume_pct())
                                ></span>
                            </span>
                            <span
                                class="mh-player-vol-thumb"
                                aria-hidden="true"
                                style:left=move || format!("{}%", effective_volume_pct())
                            ></span>
                            <input
                                id="mhp-vol-slider"
                                type="range"
                                class="mh-player-vol-input"
                                min="0"
                                max="100"
                                step="1"
                                aria-label="Volume"
                                aria-valuetext=move || format!("{}%", effective_volume_pct())
                                prop:value=move || effective_volume_pct().to_string()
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

                    {move || {
                        if is_live() {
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
                        } else {
                            view! {
                                <button
                                    id="mhp-btn-time"
                                    type="button"
                                    class="mh-player-time-btn mh-player-desktop-ctrl"
                                    data-mode=move || ui.time_mode.get().attr()
                                    aria-label=move || {
                                        format!(
                                            "{} / {}, {}",
                                            elapsed_text(),
                                            secondary_time_text(),
                                            next_time_mode_hint()
                                        )
                                    }
                                    title="Cycle between total duration, remaining time, and ends-at time"
                                    on:click=move |ev: MouseEvent| {
                                        ui.time_mode.update(|m| *m = m.next());
                                        clock_ms.set(js_sys::Date::now());
                                        after_pointer_action(&ev, ui);
                                        ui.bump_osd(controller);
                                    }
                                >
                                    <span class="mh-player-time-cur">{elapsed_text}</span>
                                    <span class="mh-player-time-sep" aria-hidden="true">"/"</span>
                                    <span class="mh-player-time-total">{secondary_time_text}</span>
                                </button>
                            }
                            .into_any()
                        }
                    }}
                </div>

                <div class="mh-player-controls-right">
                    {move || {
                        sleep_chip_label().map(|label| {
                            let aria = format!("Sleep timer active: {label}");
                            let cls = if is_live() {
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

                    <Show when=show_rate_pill>
                        <button
                            type="button"
                            class="mh-player-rate-pill mh-player-desktop-ctrl"
                            aria-haspopup="dialog"
                            aria-label=move || {
                                format!("Playback speed {}", format_rate_chip(controller.playback_rate.get()))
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
                            {move || format_rate_chip(controller.playback_rate.get())}
                        </button>
                    </Show>

                    <Show when=has_subtitles>
                        <button
                            id="mhp-btn-cc"
                            type="button"
                            class=move || {
                                let mut c = String::from("mh-player-icon-btn");
                                if cc_open() {
                                    c.push_str(" mh-player-icon-btn--open");
                                }
                                if cc_indicated() {
                                    c.push_str(" mh-player-icon-btn--indicated");
                                }
                                c
                            }
                            aria-label="Subtitles"
                            aria-haspopup="dialog"
                            aria-expanded=move || cc_open().to_string()
                            aria-controls=move || cc_open().then_some("mhp-active-menu")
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

                    <Show when=has_audio>
                        <button
                            id="mhp-btn-audio"
                            type="button"
                            class=move || {
                                if audio_open() {
                                    "mh-player-icon-btn mh-player-icon-btn--open"
                                } else {
                                    "mh-player-icon-btn"
                                }
                            }
                            aria-label="Audio track"
                            aria-haspopup="dialog"
                            aria-expanded=move || audio_open().to_string()
                            aria-controls=move || audio_open().then_some("mhp-active-menu")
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

                    <Show when=has_queue>
                        <button
                            id="mhp-btn-episodes"
                            type="button"
                            class=move || {
                                if episodes_open() {
                                    "mh-player-icon-btn mh-player-icon-btn--open"
                                } else {
                                    "mh-player-icon-btn"
                                }
                            }
                            aria-label=move || if is_live() { "Channels" } else { "Episodes" }
                            aria-expanded=move || episodes_open().to_string()
                            aria-controls=move || episodes_open().then_some("mhp-side-panel")
                            title=move || if is_live() { "Channel guide" } else { "Episodes" }
                            on:click=move |ev: MouseEvent| {
                                let panel = if is_live() {
                                    PlayerPanel::Channels
                                } else {
                                    PlayerPanel::Episodes
                                };
                                ui.toggle_panel(panel, "mhp-btn-episodes", ev.detail() == 0, controller);
                            }
                        >
                            {move || {
                                if is_live() {
                                    view! { <Icon name=IconName::Tv /> }.into_any()
                                } else {
                                    view! { <Icon name=IconName::ListVideo /> }.into_any()
                                }
                            }}
                        </button>
                    </Show>

                    <Show when=has_chapters>
                        <button
                            id="mhp-btn-chapters"
                            type="button"
                            class=move || {
                                if chapters_open() {
                                    "mh-player-icon-btn mh-player-icon-btn--open"
                                } else {
                                    "mh-player-icon-btn"
                                }
                            }
                            aria-label="Chapters"
                            aria-expanded=move || chapters_open().to_string()
                            aria-controls=move || chapters_open().then_some("mhp-side-panel")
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
                            <Icon name=IconName::ListOrdered />
                        </button>
                    </Show>

                    <button
                        id="mhp-btn-settings"
                        type="button"
                        class=move || {
                            let mut c = String::from("mh-player-icon-btn");
                            if settings_open() {
                                c.push_str(" mh-player-icon-btn--open");
                            }
                            if settings_modified() {
                                c.push_str(" mh-player-icon-btn--indicated");
                            }
                            c
                        }
                        aria-label="Settings"
                        aria-haspopup="dialog"
                        aria-expanded=move || settings_open().to_string()
                        aria-controls=move || settings_open().then_some("mhp-active-menu")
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
                            class=move || {
                                if controller.pip.get() {
                                    "mh-player-icon-btn mh-player-icon-btn--indicated mh-player-pip-btn"
                                } else {
                                    "mh-player-icon-btn mh-player-pip-btn"
                                }
                            }
                            aria-label=move || {
                                if controller.pip.get() {
                                    "Exit Picture in Picture"
                                } else {
                                    "Picture in Picture"
                                }
                            }
                            aria-pressed=move || controller.pip.get().to_string()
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
