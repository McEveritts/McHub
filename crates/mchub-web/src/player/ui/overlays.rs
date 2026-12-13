//! Full-stage and floating overlays: resume prompt, skip segment, Up Next, end card,
//! error recovery (with offline detection & auto-retry), playback stats, and keyboard shortcuts.

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{ticks_to_secs, MediaSegmentKind, PlayerQueueEntry};
use web_sys::{FocusEvent, KeyboardEvent, MouseEvent, PointerEvent};

use crate::icons::{Icon, IconName};
use crate::player::integrations::report_problem;
use crate::player::{PlayerController, PlayerStatus, StartAt, UpNextReason};

use super::controls::{on_osd_focusin, on_osd_focusout};
use super::format::{
    episode_code, episode_short_badge, format_bitrate, format_bitrate_f64, format_duration_short,
    format_remaining, format_time, progress_ratio, segment_kind_label, segment_skip_label, MINUS,
};
use super::state::{exit_watch, focus_initial_in, trap_tab_focus, FeedbackSide, UiState};

fn is_navigator_offline() -> bool {
    web_sys::window()
        .map(|w| !w.navigator().on_line())
        .unwrap_or(false)
}

#[component]
pub fn ResumeOverlay(controller: PlayerController) -> impl IntoView {
    let primary_btn = NodeRef::<leptos::html::Button>::new();
    let backdrop_failed = RwSignal::new(false);
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);

    on_cleanup(move || {
        let _ = focus_timer.try_update_value(|slot| slot.take());
    });

    Effect::new(move |_| {
        let _ = controller
            .item
            .with(|i| i.as_ref().map(|x| x.item.id.clone()));
        backdrop_failed.set(false);
    });

    Effect::new(move |_| {
        if controller.status.get() == PlayerStatus::AwaitingStart {
            let timer = Timeout::new(0, move || {
                if let Some(btn) = primary_btn.try_get_untracked().flatten() {
                    let _ = btn.focus();
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
        }
    });

    view! {
        {move || {
            if controller.status.get() != PlayerStatus::AwaitingStart {
                return None;
            }
            let item = controller.item.get()?.item;
            let resume_secs = ticks_to_secs(item.resume_position_ticks);
            // When the browser blocked autoplay the media is already attached at its start
            // position, so offer a single Play card instead of the resume choice.
            let has_resume = !controller.autoplay_blocked.get()
                && item.resume_position_ticks > 0
                && resume_secs >= 1.0;
            let runtime_secs = item.runtime_ticks.map(ticks_to_secs);
            let progress_pct = runtime_secs
                .and_then(|dur| progress_ratio(0.0, dur, resume_secs))
                .map(|r| (r * 100.0).clamp(0.0, 100.0));
            let runtime_short = item
                .runtime_ticks
                .map(format_duration_short)
                .filter(|s| !s.is_empty());
            let backdrop = item.backdrop_url.clone().or_else(|| item.image_url.clone());
            let title = item.title.clone();
            let play_aria = format!("Play {title}");

            Some(view! {
                <section class="mh-player-stage-overlay" aria-label="Start playback">
                    {move || match (&backdrop, backdrop_failed.get()) {
                        (Some(url), false) if !url.trim().is_empty() => Some(view! {
                            <img
                                class="mh-player-backdrop-img"
                                src=url.clone()
                                alt=""
                                on:error=move |_| backdrop_failed.set(true)
                            />
                        }),
                        _ => None,
                    }}
                    <div class="mh-player-backdrop-scrim" aria-hidden="true"></div>

                    <div class="mh-player-overlay-top">
                        <button
                            id="mhp-overlay-back"
                            type="button"
                            class="mh-player-bar-btn"
                            aria-label="Back"
                            on:click=move |_| exit_watch(controller)
                        >
                            <Icon name=IconName::ArrowLeft />
                            <span>"Back"</span>
                        </button>
                    </div>

                    <div class="mh-player-stage-scroll af-v2-scroll">
                        {if has_resume {
                            view! {
                                <div class="mh-player-card mh-player-card--resume">
                                    <div class="mh-player-card-meta">
                                        {item.subtitle.map(|sub| view! { <span>{sub}</span> })}
                                        {item.official_rating.map(|r| view! { <span class="mh-player-card-badge">{r}</span> })}
                                        {runtime_short.map(|rt| view! { <span class="mh-player-card-badge">{rt}</span> })}
                                    </div>
                                    <h1 class="mh-player-card-title">{title}</h1>
                                    {item.overview.map(|ov| view! { <p class="mh-player-card-detail">{ov}</p> })}

                                    {progress_pct.map(|pct| {
                                        let left_label = runtime_secs.map(|dur| {
                                            format!("{} left", format_remaining(resume_secs, dur).trim_start_matches('\u{2212}'))
                                        });
                                        view! {
                                            <div class="mh-player-resume-progress">
                                                <div class="mh-player-resume-track" aria-hidden="true">
                                                    <span
                                                        class="mh-player-resume-fill"
                                                        style:width=format!("{pct:.1}%")
                                                    ></span>
                                                </div>
                                                <div class="mh-player-resume-times">
                                                    <span>{format!("{} watched", format_time(resume_secs))}</span>
                                                    {left_label.map(|l| view! { <span>{l}</span> })}
                                                </div>
                                            </div>
                                        }
                                    })}

                                    <div class="mh-player-card-actions">
                                        <button
                                            id="mhp-btn-resume"
                                            node_ref=primary_btn
                                            type="button"
                                            class="mh-player-cta-primary"
                                            on:click=move |_| controller.start(StartAt::Resume)
                                        >
                                            <Icon name=IconName::Play />
                                            <span>{format!("Resume from {}", format_time(resume_secs))}</span>
                                        </button>
                                        <button
                                            id="mhp-btn-start-over"
                                            type="button"
                                            class="mh-player-cta-secondary"
                                            on:click=move |_| controller.start(StartAt::Beginning)
                                        >
                                            <Icon name=IconName::RotateCcw />
                                            <span>"Start over"</span>
                                        </button>
                                    </div>
                                </div>
                            }
                            .into_any()
                        } else {
                            view! {
                                <div class="mh-player-card mh-player-card--autoplay">
                                    <div class="mh-player-card-meta">
                                        {item.subtitle.map(|sub| view! { <span>{sub}</span> })}
                                        {item.official_rating.map(|r| view! { <span class="mh-player-card-badge">{r}</span> })}
                                        {runtime_short.map(|rt| view! { <span class="mh-player-card-badge">{rt}</span> })}
                                    </div>
                                    <h1 class="mh-player-card-title">{title}</h1>
                                    <p class="mh-player-card-detail">
                                        "Your browser paused automatic playback. Select Play to start watching."
                                    </p>
                                    <div class="mh-player-card-actions">
                                        <button
                                            id="mhp-btn-autoplay-play"
                                            node_ref=primary_btn
                                            type="button"
                                            class="mh-player-cta-primary"
                                            aria-label=play_aria
                                            on:click=move |_| controller.play()
                                        >
                                            <Icon name=IconName::Play />
                                            <span>"Play"</span>
                                        </button>
                                    </div>
                                </div>
                            }
                            .into_any()
                        }}
                    </div>
                </section>
            })
        }}
    }
}

#[component]
fn UpNextThumb(entry: PlayerQueueEntry) -> impl IntoView {
    let failed = RwSignal::new(false);
    let badge = episode_short_badge(entry.episode_number, 0);
    view! {
        <div class="mh-player-upnext-thumb" aria-hidden="true">
            {move || match (&entry.image_url, failed.get()) {
                (Some(url), false) if !url.trim().is_empty() => view! {
                    <img
                        class="mh-player-upnext-thumb-img"
                        src=url.clone()
                        alt=""
                        on:error=move |_| failed.set(true)
                    />
                }
                .into_any(),
                _ => view! {
                    <div class="mh-player-upnext-thumb-fallback">
                        <Icon name=IconName::Tv class="af-icon--lg" />
                        <span>{badge.clone()}</span>
                    </div>
                }
                .into_any(),
            }}
        </div>
    }
}

fn up_next_eyebrow(entry: &PlayerQueueEntry) -> String {
    match episode_code(entry.season_number, entry.episode_number, false) {
        Some(code) => format!("Up next · {code}"),
        None => "Up next".to_string(),
    }
}

/// Cancelling Up Next puts Skip credits where Cancel was. Ignore presses on it this long, so the
/// rest of a double tap or click on Cancel doesn't skip the credits.
const SKIP_AFTER_CANCEL_GUARD_MS: f64 = 500.0;

#[component]
pub fn CornerActionStack(
    controller: PlayerController,
    ui: UiState,
    osd_visible: Signal<bool>,
) -> impl IntoView {
    let countdown_peak = RwSignal::new(Option::<(String, u32)>::None);
    // Whether the latest press on the stack began while the controls were hidden.
    let pressed_while_hidden = StoredValue::new(false);
    let skip_ignored_until = StoredValue::new(f64::NEG_INFINITY);
    // Reveal the controls after an action on the stack. If the press began with them hidden,
    // they appear under the finger, so they ignore taps for a moment.
    let reveal_after = move |ev: &MouseEvent| {
        if ev.detail() > 0 && pressed_while_hidden.get_value() {
            pressed_while_hidden.set_value(false);
            ui.guard_taps_briefly();
        }
        ui.bump_osd(controller);
    };

    Effect::new(move |_| {
        let up = controller.up_next.get();
        match up {
            Some(state) => {
                if let Some(secs) = state.countdown_secs {
                    countdown_peak.update(|slot| match slot {
                        Some((id, peak)) if *id == state.entry.id => {
                            if secs > *peak {
                                *peak = secs;
                            }
                        }
                        _ => *slot = Some((state.entry.id.clone(), secs.max(1))),
                    });
                }
            }
            None => countdown_peak.set(None),
        }
    });

    let up_next_showing = Memo::new(move |_| {
        !ui.repeat_one.get()
            && controller.status.get() != PlayerStatus::Ended
            && controller.up_next.with(|u| {
                u.as_ref()
                    .is_some_and(|st| st.reason != UpNextReason::Ended)
            })
    });

    view! {
        <div
            class="mh-player-corner-stack"
            data-osd-visible=move || osd_visible.get().to_string()
            data-has-panel=move || ui.active_panel.get().is_some().to_string()
            data-menu-open=move || ui.active_menu.get().is_some().to_string()
            on:pointerdown=move |_ev: PointerEvent| {
                // Revealing the controls raises this stack above the dock and brings the dock
                // over the spot being pressed, so a tap on Skip or Up Next while they're hidden
                // would land on a dock button. Leave them hidden until the press has acted
                // (see `reveal_after`).
                let hidden = !osd_visible.get_untracked();
                pressed_while_hidden.set_value(hidden);
                if hidden {
                    return;
                }
                ui.pointer_down_in_chrome.set(true);
                ui.bump_osd(controller);
            }
            on:click=move |ev: MouseEvent| {
                // A tap on the card outside its buttons reveals hidden controls, as a tap on the
                // stage would. The buttons reveal them from their own handlers.
                if !osd_visible.get_untracked() && !crate::api::event_within(&ev, "button") {
                    reveal_after(&ev);
                }
            }
            on:focusin=move |ev: FocusEvent| on_osd_focusin(&ev, ui, controller)
            on:focusout=move |ev: FocusEvent| on_osd_focusout(&ev, ui, controller)
        >
            {move || {
                let status = controller.status.get();
                if !matches!(status, PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering) {
                    return None;
                }
                let seg = controller.active_segment.get()?;
                // When the Up Next card is showing, "Play now" supersedes "Skip credits".
                if seg.kind == MediaSegmentKind::Outro && up_next_showing.get() {
                    return None;
                }
                let label = segment_skip_label(seg.kind);
                let kind_name = segment_kind_label(seg.kind);
                Some(view! {
                    <button
                        id="mhp-btn-skip-segment"
                        type="button"
                        class="mh-player-skip-btn"
                        aria-label=label
                        on:click=move |ev: MouseEvent| {
                            if ev.detail() > 0 && js_sys::Date::now() < skip_ignored_until.get_value() {
                                return;
                            }
                            controller.skip_segment();
                            ui.show_feedback(FeedbackSide::Right, format!("Skipped {kind_name}"), false);
                            ui.announce(format!("Skipped {kind_name}"));
                            // The button goes away with the segment, so focus moves to the stage
                            // for keyboard and pointer alike (as Esc does).
                            ui.focus_in_osd.set(false);
                            ui.focus_stage();
                            reveal_after(&ev);
                        }
                    >
                        <span>{label}</span>
                        <Icon name=IconName::SkipForward class="af-icon--sm" />
                        <kbd class="mh-player-skip-kbd" aria-hidden="true">"S"</kbd>
                    </button>
                })
            }}

            {move || {
                if ui.repeat_one.get() {
                    return None;
                }
                let up = controller.up_next.get()?;
                if up.reason == UpNextReason::Ended
                    || controller.status.get() == PlayerStatus::Ended
                {
                    return None;
                }
                let eyebrow = up_next_eyebrow(&up.entry);
                let title = up.entry.title.clone();
                let entry_for_thumb = up.entry.clone();
                let countdown = up.countdown_secs;
                let bar_pct = countdown.map(|secs| {
                    let peak = countdown_peak
                        .get()
                        .filter(|(id, _)| *id == up.entry.id)
                        .map_or(secs.max(1), |(_, p)| p.max(1));
                    (f64::from(secs) / f64::from(peak) * 100.0).clamp(0.0, 100.0)
                });
                Some(view! {
                    <aside class="mh-player-upnext" aria-label="Up next">
                        <div class="mh-player-upnext-top">
                            <UpNextThumb entry=entry_for_thumb />
                            <div class="mh-player-upnext-copy">
                                <span class="mh-player-upnext-eyebrow">{eyebrow}</span>
                                <h2 class="mh-player-upnext-title">{title}</h2>
                                {countdown.map(|secs| {
                                    let is_paused = controller.status.get() == PlayerStatus::Paused;
                                    view! {
                                        <span class="mh-player-upnext-count">
                                            {if is_paused {
                                                format!("Paused · {secs} s left")
                                            } else {
                                                format!("Starting in {secs} s")
                                            }}
                                        </span>
                                    }
                                })}
                            </div>
                        </div>
                        {bar_pct.map(|pct| {
                            view! {
                                <div class="mh-player-upnext-track" aria-hidden="true">
                                    <span
                                        class="mh-player-upnext-fill"
                                        style:width=format!("{pct:.1}%")
                                    ></span>
                                </div>
                            }
                        })}
                        <div class="mh-player-upnext-actions">
                            <button
                                id="mhp-btn-upnext-play"
                                type="button"
                                class="mh-player-cta-primary mh-player-cta-primary--sm"
                                on:click=move |_| controller.play_next()
                            >
                                <Icon name=IconName::Play class="af-icon--sm" />
                                <span>"Play now"</span>
                            </button>
                            <button
                                id="mhp-btn-upnext-cancel"
                                type="button"
                                class="mh-player-cta-secondary mh-player-cta-secondary--sm"
                                on:click=move |ev: MouseEvent| {
                                    controller.cancel_up_next();
                                    skip_ignored_until
                                        .set_value(js_sys::Date::now() + SKIP_AFTER_CANCEL_GUARD_MS);
                                    // The card goes away, so focus moves to the stage.
                                    ui.focus_in_osd.set(false);
                                    ui.focus_stage();
                                    reveal_after(&ev);
                                }
                            >
                                "Cancel"
                            </button>
                        </div>
                    </aside>
                })
            }}
        </div>
    }
}

#[component]
pub fn EndCardOverlay(controller: PlayerController) -> impl IntoView {
    let primary_btn = NodeRef::<leptos::html::Button>::new();
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);

    on_cleanup(move || {
        let _ = focus_timer.try_update_value(|slot| slot.take());
    });

    // Move focus to primary CTA on entering Ended and also when cancelling Up Next swaps the card.
    Effect::new(move |_| {
        let ended = controller.status.get() == PlayerStatus::Ended;
        let _has_up_next = controller.up_next.with(Option::is_some);
        if ended {
            let timer = Timeout::new(0, move || {
                if let Some(btn) = primary_btn.try_get_untracked().flatten() {
                    let _ = btn.focus();
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
        }
    });

    view! {
        {move || {
            if controller.status.get() != PlayerStatus::Ended {
                return None;
            }
            let up = controller.up_next.get();
            let current = controller.item.get().map(|i| i.item);
            let has_current = current.is_some();
            let title = current.as_ref().map(|i| i.title.clone()).unwrap_or_default();
            let subtitle = current
                .and_then(|i| i.subtitle)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let show_top_back = up.is_some();
            let can_toggle_userdata = !controller.is_live.get() && has_current;
            let render_userdata_toggles = move || {
                can_toggle_userdata.then(|| {
                    view! {
                        <div class="mh-player-end-userdata">
                            <button
                                type="button"
                                class=move || {
                                    if controller.is_favorite.get() {
                                        "mh-player-cta-ghost mh-player-end-toggle mh-player-end-toggle--fav"
                                    } else {
                                        "mh-player-cta-ghost mh-player-end-toggle"
                                    }
                                }
                                aria-pressed=move || controller.is_favorite.get().to_string()
                                aria-disabled=move || controller.favorite_busy.get().to_string()
                                on:click=move |_| controller.toggle_favorite()
                            >
                                {move || {
                                    if controller.is_favorite.get() {
                                        view! { <Icon name=IconName::Heart class="af-icon--sm af-icon--filled" /> }.into_any()
                                    } else {
                                        view! { <Icon name=IconName::Heart class="af-icon--sm" /> }.into_any()
                                    }
                                }}
                                <span>"Favorite"</span>
                            </button>
                            <button
                                type="button"
                                class=move || {
                                    if controller.is_played.get() {
                                        "mh-player-cta-ghost mh-player-end-toggle mh-player-end-toggle--played"
                                    } else {
                                        "mh-player-cta-ghost mh-player-end-toggle"
                                    }
                                }
                                aria-pressed=move || controller.is_played.get().to_string()
                                aria-disabled=move || controller.played_busy.get().to_string()
                                on:click=move |_| controller.toggle_played()
                            >
                                {move || {
                                    if controller.is_played.get() {
                                        view! { <Icon name=IconName::CheckCircle class="af-icon--sm" /> }.into_any()
                                    } else {
                                        view! { <Icon name=IconName::Check class="af-icon--sm" /> }.into_any()
                                    }
                                }}
                                <span>"Watched"</span>
                            </button>
                        </div>
                    }
                })
            };

            Some(view! {
                <section class="mh-player-stage-overlay" aria-label="Playback ended">
                    <div class="mh-player-backdrop-scrim" aria-hidden="true"></div>
                    {show_top_back.then(|| view! {
                        <div class="mh-player-overlay-top">
                            <button
                                type="button"
                                class="mh-player-bar-btn"
                                aria-label="Back"
                                on:click=move |_| exit_watch(controller)
                            >
                                <Icon name=IconName::ArrowLeft />
                                <span>"Back"</span>
                            </button>
                        </div>
                    })}

                    <div class="mh-player-stage-scroll af-v2-scroll">
                        {match up {
                            Some(next_state) => {
                                let eyebrow = up_next_eyebrow(&next_state.entry);
                                let next_title = next_state.entry.title.clone();
                                let runtime = next_state
                                    .entry
                                    .runtime_ticks
                                    .map(format_duration_short)
                                    .filter(|s| !s.is_empty());
                                view! {
                                    <div class="mh-player-card">
                                        <div class="mh-player-card-meta">
                                            <span>{eyebrow}</span>
                                            {runtime.map(|rt| view! { <span class="mh-player-card-badge">{rt}</span> })}
                                        </div>
                                        <h1 class="mh-player-card-title">{next_title}</h1>
                                        <p class="mh-player-card-detail">
                                            {format!("Finished {title}.")}
                                        </p>
                                        <div class="mh-player-card-actions">
                                            <button
                                                id="mhp-btn-end-next"
                                                node_ref=primary_btn
                                                type="button"
                                                class="mh-player-cta-primary"
                                                on:click=move |_| controller.play_next()
                                            >
                                                <Icon name=IconName::Play />
                                                <span>"Play now"</span>
                                            </button>
                                            <button
                                                type="button"
                                                class="mh-player-cta-secondary"
                                                on:click=move |_| controller.start(StartAt::Beginning)
                                            >
                                                <Icon name=IconName::RotateCcw />
                                                <span>"Watch again"</span>
                                            </button>
                                            <button
                                                type="button"
                                                class="mh-player-cta-ghost"
                                                on:click=move |_| controller.cancel_up_next()
                                            >
                                                "Cancel"
                                            </button>
                                        </div>
                                        {render_userdata_toggles()}
                                    </div>
                                }
                                .into_any()
                            }
                            None => {
                                let meta_line = match subtitle {
                                    Some(s) => format!("Finished watching · {s}"),
                                    None => "Finished watching".to_string(),
                                };
                                view! {
                                    <div class="mh-player-card mh-player-card--end">
                                        <div class="mh-player-card-meta">
                                            <span>{meta_line}</span>
                                        </div>
                                        <h1 class="mh-player-card-title">{title}</h1>
                                        <div class="mh-player-card-actions">
                                            <button
                                                id="mhp-btn-watch-again"
                                                node_ref=primary_btn
                                                type="button"
                                                class="mh-player-cta-primary"
                                                on:click=move |_| controller.start(StartAt::Beginning)
                                            >
                                                <Icon name=IconName::RotateCcw />
                                                <span>"Watch again"</span>
                                            </button>
                                            <button
                                                id="mhp-btn-end-back"
                                                type="button"
                                                class="mh-player-cta-secondary"
                                                on:click=move |_| exit_watch(controller)
                                            >
                                                <Icon name=IconName::ArrowLeft />
                                                <span>"Back"</span>
                                            </button>
                                        </div>
                                        {render_userdata_toggles()}
                                    </div>
                                }
                                .into_any()
                            }
                        }}
                    </div>
                </section>
            })
        }}
    }
}

#[component]
pub fn ErrorOverlay(controller: PlayerController, ui: UiState) -> impl IntoView {
    let section_ref = NodeRef::<leptos::html::Section>::new();
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let is_offline = RwSignal::new(is_navigator_offline());

    let offline_handle = window_event_listener(leptos::ev::offline, move |_| {
        let _ = is_offline.try_set(true);
    });
    let online_handle = window_event_listener(leptos::ev::online, move |_| {
        let _ = is_offline.try_set(false);
        // Only errors that offer "Try again" retry on their own; a codec or permission error
        // would just fail the same way again.
        let recoverable = controller
            .error
            .try_with_untracked(|err| err.as_ref().is_some_and(|e| e.recoverable))
            .unwrap_or(false);
        if recoverable && controller.status.try_get_untracked() == Some(PlayerStatus::Error) {
            ui.announce("Back online, retrying playback");
            controller.retry();
        }
    });
    on_cleanup(move || {
        offline_handle.remove();
        online_handle.remove();
        let _ = focus_timer.try_update_value(|slot| slot.take());
    });

    Effect::new(move |_| {
        let is_err = controller.status.get() == PlayerStatus::Error;
        let _err = controller.error.get();
        let _off = is_offline.get();
        if is_err {
            let now_offline = is_navigator_offline();
            if is_offline.get_untracked() != now_offline {
                is_offline.set(now_offline);
            }
            let timer = Timeout::new(0, move || {
                if let Some(section) = section_ref.try_get_untracked().flatten() {
                    focus_initial_in(
                        section.as_ref(),
                        Some("#mhp-btn-retry, #mhp-btn-error-back"),
                    );
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
        }
    });

    view! {
        {move || {
            if controller.status.get() != PlayerStatus::Error {
                return None;
            }
            let offline = is_offline.get() || is_navigator_offline();
            let err = controller.error.get().unwrap_or_default();
            let recoverable = err.recoverable;
            // Only a recoverable error retries when the connection returns (see the `online`
            // listener), so only that card turns into the offline message.
            let offline_retry = offline && recoverable;
            let item_meta = controller.item.with(|opt| {
                let item = &opt.as_ref()?.item;
                let t = item.title.trim();
                if t.is_empty() {
                    return None;
                }
                let sub = item
                    .subtitle
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != t)
                    .map(str::to_string);
                Some((t.to_string(), sub))
            });
            let title = if offline_retry {
                "You're offline".to_string()
            } else if err.title.trim().is_empty() {
                "Playback ran into a problem".to_string()
            } else {
                err.title
            };
            let detail = if offline_retry {
                "Check your internet connection. Playback will retry automatically once you're back online."
                    .to_string()
            } else if err.detail.trim().is_empty() {
                "Try loading the video again, or report the problem so an admin can inspect it."
                    .to_string()
            } else {
                err.detail
            };

            Some(view! {
                <section
                    node_ref=section_ref
                    class="mh-player-stage-overlay"
                    role="alert"
                    aria-label="Playback error"
                >
                    <div class="mh-player-backdrop-scrim" aria-hidden="true"></div>
                    <div class="mh-player-stage-scroll af-v2-scroll">
                        <div class="mh-player-card mh-player-card--error">
                            <span class="mh-player-error-icon" aria-hidden="true">
                                <Icon name=IconName::CircleAlert class="af-icon--lg" />
                            </span>
                            {item_meta.map(|(item_title, item_sub)| view! {
                                <div class="mh-player-card-meta">
                                    <span>{item_title}</span>
                                    {item_sub.map(|s| view! { <span class="mh-player-card-badge">{s}</span> })}
                                </div>
                            })}
                            <h1 class="mh-player-card-title">{title}</h1>
                            <p class="mh-player-card-detail">{detail}</p>
                            <div class="mh-player-card-actions">
                                {if recoverable {
                                    view! {
                                        <button
                                            id="mhp-btn-retry"
                                            type="button"
                                            class="mh-player-cta-primary"
                                            on:click=move |_| controller.retry()
                                        >
                                            <Icon name=IconName::RefreshCw />
                                            <span>"Try again"</span>
                                        </button>
                                        {(!offline).then(|| view! {
                                            <button
                                                id="mhp-btn-error-report"
                                                type="button"
                                                class="mh-player-cta-secondary"
                                                on:click=move |_| report_problem(controller)
                                            >
                                                <Icon name=IconName::TriangleAlert />
                                                <span>"Report a problem"</span>
                                            </button>
                                        })}
                                        <button
                                            id="mhp-btn-error-back"
                                            type="button"
                                            class="mh-player-cta-secondary"
                                            on:click=move |_| exit_watch(controller)
                                        >
                                            <Icon name=IconName::ArrowLeft />
                                            <span>"Back"</span>
                                        </button>
                                    }
                                    .into_any()
                                } else {
                                    view! {
                                        <button
                                            id="mhp-btn-error-back"
                                            type="button"
                                            class="mh-player-cta-primary"
                                            on:click=move |_| exit_watch(controller)
                                        >
                                            <Icon name=IconName::ArrowLeft />
                                            <span>"Back"</span>
                                        </button>
                                        {(!offline).then(|| view! {
                                            <button
                                                id="mhp-btn-error-report"
                                                type="button"
                                                class="mh-player-cta-secondary"
                                                on:click=move |_| report_problem(controller)
                                            >
                                                <Icon name=IconName::TriangleAlert />
                                                <span>"Report a problem"</span>
                                            </button>
                                        })}
                                    }
                                    .into_any()
                                }}
                            </div>
                        </div>
                    </div>
                </section>
            })
        }}
    }
}

#[component]
pub fn StatsPanel(
    controller: PlayerController,
    ui: UiState,
    osd_visible: Signal<bool>,
) -> impl IntoView {
    view! {
        {move || {
            if !ui.stats_open.get()
                || matches!(
                    controller.status.get(),
                    PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error
                )
            {
                return None;
            }
            let stats = controller.stats.get();
            let session = controller.session.get();
            let selected_audio = controller.selected_audio.get();
            let transcoding = stats.server.as_ref().and_then(|s| s.transcoding.as_ref());

            let play_method = stats
                .server
                .as_ref()
                .map(|s| s.play_method)
                .or_else(|| session.as_ref().map(|s| s.play_method))
                .unwrap_or_default();
            let engine = if stats.engine.trim().is_empty() {
                "—".to_string()
            } else {
                stats.engine.clone()
            };
            let playback_val = format!("{engine} · {}", play_method.label());

            let container_val = transcoding
                .and_then(|t| t.container.as_deref())
                .or_else(|| session.as_ref().and_then(|s| s.container.as_deref()))
                .map(str::to_ascii_uppercase)
                .unwrap_or_else(|| "—".to_string());

            let source_video = session.as_ref().and_then(|s| s.video.as_ref());
            let video_val = {
                let src_codec = source_video
                    .and_then(|v| v.codec.as_deref())
                    .map(str::to_ascii_uppercase);
                let src_profile = source_video.and_then(|v| v.profile.as_deref());
                let src_range = source_video
                    .and_then(|v| v.video_range_type.as_deref().or(v.video_range.as_deref()))
                    .filter(|r| !r.eq_ignore_ascii_case("SDR"));
                let mut parts = Vec::new();
                if let Some(c) = src_codec {
                    if let Some(p) = src_profile {
                        parts.push(format!("{c} {p}"));
                    } else {
                        parts.push(c);
                    }
                }
                if let Some(r) = src_range {
                    parts.push(r.to_string());
                }
                let mut text = parts.join(" · ");
                if let Some(tc) = transcoding {
                    if let Some(tc_codec) = tc.video_codec.as_deref() {
                        let upper = tc_codec.to_ascii_uppercase();
                        if tc.is_video_direct {
                            if text.is_empty() {
                                text = format!("{upper} (direct)");
                            } else {
                                text.push_str(" (direct)");
                            }
                        } else if text.is_empty() {
                            text = upper;
                        } else {
                            text.push_str(&format!(" → {upper}"));
                        }
                    }
                }
                if text.is_empty() {
                    "—".to_string()
                } else {
                    text
                }
            };

            let audio_val = {
                let track = session.as_ref().and_then(|s| {
                    selected_audio
                        .and_then(|idx| s.audio_tracks.iter().find(|t| t.index == idx))
                        .or_else(|| s.audio_tracks.first())
                });
                let mut base = Vec::new();
                if let Some(tr) = track {
                    if let Some(c) = tr.codec.as_deref() {
                        base.push(c.to_ascii_uppercase());
                    }
                    if let Some(layout) = tr.channel_layout.as_deref() {
                        base.push(layout.to_string());
                    } else if let Some(ch) = tr.channels {
                        base.push(format!("{ch}ch"));
                    }
                }
                let mut text = base.join(" · ");
                if let Some(tc) = transcoding {
                    if let Some(tc_audio) = tc.audio_codec.as_deref() {
                        let upper = tc_audio.to_ascii_uppercase();
                        let ch = tc
                            .audio_channels
                            .map(|n| format!(" {n}ch"))
                            .unwrap_or_default();
                        if !tc.is_audio_direct {
                            if text.is_empty() {
                                text = format!("{upper}{ch}");
                            } else {
                                text.push_str(&format!(" → {upper}{ch}"));
                            }
                        }
                    }
                }
                if text.is_empty() {
                    "—".to_string()
                } else {
                    text
                }
            };

            let resolution_val = {
                let dims = transcoding
                    .and_then(|t| t.width.zip(t.height))
                    .or_else(|| source_video.and_then(|v| v.width.zip(v.height)));
                let fps = transcoding
                    .and_then(|t| t.framerate)
                    .or_else(|| source_video.and_then(|v| v.frame_rate));
                match (dims, fps) {
                    (Some((w, h)), Some(f)) if f.is_finite() && f > 0.0 => {
                        format!("{w}×{h} @ {f:.2} fps")
                    }
                    (Some((w, h)), _) => format!("{w}×{h}"),
                    _ => "—".to_string(),
                }
            };

            let decoded_val = stats
                .video_resolution
                .or_else(|| controller.video_size.get())
                .map(|(w, h)| format!("{w}×{h}"))
                .unwrap_or_else(|| "—".to_string());

            let bitrate_val = transcoding
                .and_then(|t| t.bitrate)
                .or_else(|| session.as_ref().and_then(|s| s.bitrate))
                .map(format_bitrate)
                .unwrap_or_else(|| "—".to_string());

            let raw_reasons = transcoding
                .map(|t| t.transcode_reasons.as_slice())
                .filter(|r| !r.is_empty())
                .or_else(|| {
                    session
                        .as_ref()
                        .map(|s| s.transcode_reasons.as_slice())
                        .filter(|r| !r.is_empty())
                })
                .unwrap_or(&[]);
            let reasons: Vec<String> = raw_reasons
                .iter()
                .map(|r| crate::api::humanize_transcode_reason(r))
                .filter(|r| !r.is_empty())
                .collect();

            let hw_accel = transcoding
                .and_then(|t| t.hardware_acceleration.as_deref())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_ascii_uppercase);
            let transcode_pct = transcoding
                .and_then(|t| t.completion_percentage)
                .filter(|p| p.is_finite())
                .map(|p| format!("{:.0}%", p.clamp(0.0, 100.0)));

            let frames_val = format!("{} / {}", stats.dropped_frames, stats.total_frames);
            let buffer_val = format!("{:.1} s", stats.buffer_ahead_secs.max(0.0));
            let bandwidth_val = stats
                .bandwidth_estimate_bps
                .map(format_bitrate_f64)
                .unwrap_or_else(|| "—".to_string());

            Some(view! {
                <section
                    id="mhp-stats-panel"
                    class="mh-player-stats"
                    role="region"
                    aria-label="Playback info"
                    data-osd-visible=move || osd_visible.get().to_string()
                    on:pointerdown=move |_ev: PointerEvent| {
                        ui.pointer_down_in_chrome.set(true);
                        ui.bump_osd(controller);
                    }
                    on:focusin=move |ev: FocusEvent| on_osd_focusin(&ev, ui, controller)
                    on:focusout=move |ev: FocusEvent| on_osd_focusout(&ev, ui, controller)
                >
                    <div class="mh-player-stats-head">
                        <h2 class="mh-player-stats-title">"Playback info"</h2>
                        <button
                            type="button"
                            class="mh-player-stats-close"
                            aria-label="Close playback info"
                            on:click=move |_| {
                                ui.stats_open.set(false);
                                ui.announce("Playback info closed");
                                // The panel goes away, so focus moves to the stage.
                                ui.focus_in_osd.set(false);
                                ui.focus_stage();
                            }
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>
                    <dl class="mh-player-stats-grid af-v2-scroll">
                        <dt>"Playback"</dt><dd>{playback_val}</dd>
                        <dt>"Container"</dt><dd>{container_val}</dd>
                        <dt>"Video"</dt><dd>{video_val}</dd>
                        <dt>"Audio"</dt><dd>{audio_val}</dd>
                        <dt>"Stream"</dt><dd>{resolution_val}</dd>
                        <dt>"Decoded"</dt><dd>{decoded_val}</dd>
                        {stats.current_level.map(|lvl| view! {
                            <dt>"Rendition"</dt><dd>{lvl}</dd>
                        })}
                        <dt>"Bitrate"</dt><dd>{bitrate_val}</dd>
                        {(!reasons.is_empty()).then(|| view! {
                            <dt>"Reason"</dt><dd class="mh-player-stats-prose">{reasons.join("; ")}</dd>
                        })}
                        {hw_accel.map(|hw| view! {
                            <dt>"Hardware"</dt><dd>{hw}</dd>
                        })}
                        {transcode_pct.map(|pct| view! {
                            <dt>"Transcode"</dt><dd>{pct}</dd>
                        })}
                        <dt>"Dropped"</dt><dd>{frames_val}</dd>
                        <dt>"Buffer"</dt><dd>{buffer_val}</dd>
                        <dt>"Bandwidth"</dt><dd>{bandwidth_val}</dd>
                    </dl>
                </section>
            })
        }}
    }
}

#[component]
pub fn ShortcutsModal(controller: PlayerController, ui: UiState) -> impl IntoView {
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);

    on_cleanup(move || {
        let _ = focus_timer.try_update_value(|slot| slot.take());
    });

    Effect::new(move |_| {
        if ui.shortcuts_open.get() {
            let timer = Timeout::new(0, move || {
                if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                    focus_initial_in(el.as_ref(), Some("button"));
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
        }
    });

    let on_key_down = move |ev: KeyboardEvent| {
        if ev.is_composing() {
            return;
        }
        if let Some(el) = dialog_ref.get_untracked() {
            trap_tab_focus(el.as_ref(), &ev);
        }
    };

    view! {
        {move || {
            if !ui.shortcuts_open.get() {
                return None;
            }
            let prefs = controller.prefs.get();
            let skip_back_desc = format!("Back {} s (Shift: larger)", prefs.skip_back_secs);
            let skip_fwd_desc = format!("Forward {} s (Shift: larger)", prefs.skip_forward_secs);
            let is_live = controller.is_live.get();

            let row = |keys: &'static [&'static str], desc: String| {
                view! {
                    <div class="mh-player-shortcut-row">
                        <span class="mh-player-shortcut-desc">{desc}</span>
                        <span class="mh-player-shortcut-keys">
                            {keys
                                .iter()
                                .enumerate()
                                .map(|(i, k)| {
                                    view! {
                                        {(i > 0).then(|| view! { <span class="mh-player-shortcut-or">"/"</span> })}
                                        <kbd class="mh-player-kbd">{*k}</kbd>
                                    }
                                })
                                .collect_view()}
                        </span>
                    </div>
                }
            };

            Some(view! {
                <div class="mh-player-modal-layer">
                    <div
                        class="mh-player-scrim"
                        aria-hidden="true"
                        on:click=move |_| ui.close_shortcuts_for(false, Some(controller))
                    ></div>
                    <div
                        id="mhp-shortcuts-dialog"
                        node_ref=dialog_ref
                        class="mh-player-shortcuts"
                        role="dialog"
                        aria-modal="true"
                        aria-labelledby="mhp-shortcuts-title"
                        on:keydown=on_key_down
                    >
                        <div class="mh-player-sheet-head">
                            <h2 id="mhp-shortcuts-title" class="mh-player-sheet-title">
                                "Keyboard shortcuts"
                            </h2>
                            <button
                                type="button"
                                class="mh-player-menu-close"
                                aria-label="Close keyboard shortcuts"
                                on:click=move |ev: MouseEvent| {
                                    ui.close_shortcuts_for(ev.detail() == 0, Some(controller));
                                }
                            >
                                <Icon name=IconName::X />
                            </button>
                        </div>

                        <div class="mh-player-shortcuts-grid af-v2-scroll">
                            <div class="mh-player-shortcut-col">
                                <h3 class="mh-player-shortcut-group">"Playback"</h3>
                                {row(&["Space", "K"], "Play or pause".into())}
                                {row(&["←", "J"], skip_back_desc)}
                                {row(&["→", "L"], skip_fwd_desc)}
                                {row(&["PgDn", "PgUp"], "Previous / next chapter (slider: ±60 s)".into())}
                                {row(&[",", "."], "Step frame while paused".into())}
                                {row(&["<", ">"], "Slower or faster".into())}
                                {row(&["0–9"], "Jump to 0–90%".into())}
                                {if is_live {
                                    row(&["End"], "Jump to live when behind".into())
                                } else {
                                    row(&["Home", "End"], "Start or end".into())
                                }}
                                {row(&["N"], "Next episode or channel".into())}
                                {row(&["Shift+P"], "Previous episode or channel".into())}
                                {row(&["S"], "Skip active segment".into())}
                            </div>

                            <div class="mh-player-shortcut-col">
                                <h3 class="mh-player-shortcut-group">"Audio & subtitles"</h3>
                                {row(&["↑", "↓"], "Volume up or down 5%".into())}
                                {row(&["M"], "Mute or unmute".into())}
                                {row(&["C"], "Cycle subtitles".into())}
                                {row(&["G", "H"], format!("Subtitle offset {MINUS}0.1 s / +0.1 s"))}
                                {row(&["A"], "Cycle audio track".into())}

                                <h3 class="mh-player-shortcut-group mh-player-shortcut-group--spaced">
                                    "View & tools"
                                </h3>
                                {row(&["F"], "Fullscreen".into())}
                                {row(&["P"], "Picture in Picture".into())}
                                {row(&["I"], "Playback info".into())}
                                {row(&["?"], "Keyboard shortcuts".into())}
                                {row(&["Esc"], "Close menu or exit fullscreen".into())}
                            </div>
                        </div>
                    </div>
                </div>
            })
        }}
    }
}
