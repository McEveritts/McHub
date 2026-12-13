//! Full-stage and floating overlays: resume prompt, skip segment, Up Next, end card,
//! error recovery (with offline detection & auto-retry), playback stats, and keyboard shortcuts.

use gloo_timers::callback::{Interval, Timeout};
use leptos::prelude::*;
use mchub_models::{ticks_to_secs, MediaSegmentKind, PlayerQueueEntry};
use web_sys::{FocusEvent, KeyboardEvent, MouseEvent, PointerEvent};

use crate::icons::{Icon, IconName};
use crate::player::integrations::report_problem;
use crate::player::{PlayerController, PlayerStatus, StartAt, UpNextReason};

use super::controls::{on_osd_focusin, on_osd_focusout};
use super::format::{
    episode_short_badge, format_bitrate, format_bitrate_f64, format_duration_short,
    format_end_clock, format_episode_code_padded, format_item_subtitle, format_remaining,
    format_time, progress_ratio, segment_kind_label, segment_skip_label, MINUS,
};
use super::state::{
    active_element_is_focus_visible, bool_attr, exit_watch, focus_initial_in, set_if_changed,
    trap_tab_focus, FeedbackSide, UiState,
};

fn is_navigator_offline() -> bool {
    web_sys::window()
        .map(|w| !w.navigator().on_line())
        .unwrap_or(false)
}

#[derive(Clone, PartialEq)]
struct ResumeCardData {
    title: String,
    subtitle: Option<String>,
    official_rating: Option<String>,
    overview: Option<String>,
    runtime_short: Option<String>,
    backdrop: Option<String>,
    resume_secs: f64,
    runtime_secs: Option<f64>,
    has_resume: bool,
}

#[component]
pub fn ResumeOverlay(controller: PlayerController) -> impl IntoView {
    let primary_btn = NodeRef::<leptos::html::Button>::new();
    let card_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_failed = RwSignal::new(false);
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let resume_clock_tick = RwSignal::new(0u64);
    let resume_clock_timer = StoredValue::new_local(Option::<Interval>::None);

    on_cleanup(move || {
        let _ = focus_timer.try_update_value(|slot| slot.take());
        let _ = resume_clock_timer.try_update_value(|slot| slot.take());
    });

    let awaiting_start = Memo::new(move |_| controller.status.get() == PlayerStatus::AwaitingStart);

    // 15s live end-time updater strictly while the Resume card is open.
    Effect::new(move |_| {
        let _ = resume_clock_timer.try_update_value(|slot| slot.take());
        if awaiting_start.get() {
            let interval = Interval::new(15_000, move || {
                let _ = resume_clock_tick.try_update(|n| *n = n.wrapping_add(1));
            });
            let _ = resume_clock_timer.try_set_value(Some(interval));
        }
    });

    Effect::new(move |_| {
        let _ = controller
            .item
            .with(|i| i.as_ref().map(|x| x.item.id.clone()));
        set_if_changed(backdrop_failed, false);
    });

    // Focus the primary CTA when opened via keyboard; on pointer open focus the card container
    // so Chromium never paints an unsolicited `:focus-visible` ring over the Resume CTA.
    Effect::new(move |_| {
        if awaiting_start.get() {
            let kb_nav = active_element_is_focus_visible();
            let timer = Timeout::new(0, move || {
                if kb_nav {
                    if let Some(btn) = primary_btn.try_get_untracked().flatten() {
                        let _ = btn.focus();
                        return;
                    }
                }
                if let Some(card) = card_ref.try_get_untracked().flatten() {
                    let _ = card.focus();
                } else if let Some(btn) = primary_btn.try_get_untracked().flatten() {
                    let _ = btn.focus();
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
        }
    });

    // Extract only the Resume card fields via `.with(...)` (zero full `PlayerItemResponse` clone).
    let card_data = Memo::new(move |_| -> Option<ResumeCardData> {
        if !awaiting_start.get() {
            return None;
        }
        let autoplay_blocked = controller.autoplay_blocked.get();
        controller.item.with(|opt| {
            let item = &opt.as_ref()?.item;
            let resume_secs = ticks_to_secs(item.resume_position_ticks);
            let has_resume =
                !autoplay_blocked && item.resume_position_ticks > 0 && resume_secs >= 1.0;
            let runtime_secs = item.runtime_ticks.map(ticks_to_secs);
            let runtime_short = item
                .runtime_ticks
                .map(format_duration_short)
                .filter(|s| !s.is_empty());
            Some(ResumeCardData {
                title: item.title.clone(),
                subtitle: format_item_subtitle(item),
                official_rating: item.official_rating.clone(),
                overview: item.overview.clone(),
                runtime_short,
                backdrop: item.backdrop_url.clone().or_else(|| item.image_url.clone()),
                resume_secs,
                runtime_secs,
                has_resume,
            })
        })
    });

    view! {
        {move || {
            let data = card_data.get()?;
            let resume_secs = data.resume_secs;
            let runtime_secs = data.runtime_secs;
            let progress_ratio_val = runtime_secs
                .and_then(|dur| progress_ratio(0.0, dur, resume_secs));
            let backdrop = data.backdrop;
            let title = data.title;
            let play_aria = format!("Play {title}");

            Some(view! {
                <section class="mh-player-stage-overlay" aria-label="Start playback">
                    {move || match (&backdrop, backdrop_failed.get()) {
                        (Some(url), false) if !url.trim().is_empty() => Some(view! {
                            <img
                                class="mh-player-backdrop-img"
                                src=url.clone()
                                alt=""
                                decoding="async"
                                on:error=move |_| set_if_changed(backdrop_failed, true)
                            />
                        }),
                        _ => None,
                    }}
                    <div class="mh-player-backdrop-scrim" aria-hidden="true"></div>

                    <div class="mh-player-overlay-top">
                        <button
                            id="mhp-overlay-back"
                            type="button"
                            class="mh-player-bar-btn mh-player-overlay-back"
                            aria-label="Back"
                            on:click=move |_| exit_watch(controller)
                        >
                            <Icon name=IconName::ArrowLeft />
                            <span>"Back"</span>
                        </button>
                    </div>

                    <div class="mh-player-stage-scroll af-v2-scroll">
                        {if data.has_resume {
                            view! {
                                <div
                                    class="mh-player-card mh-player-card--resume"
                                    node_ref=card_ref
                                    tabindex="-1"
                                >
                                    <div class="mh-player-card-meta">
                                        {data.subtitle.map(|sub| view! { <span>{sub}</span> })}
                                        {data.official_rating.map(|r| view! { <span class="mh-player-card-badge">{r}</span> })}
                                        {data.runtime_short.map(|rt| view! { <span class="mh-player-card-badge">{rt}</span> })}
                                    </div>
                                    <h1 class="mh-player-card-title">{title}</h1>
                                    {data.overview.map(|ov| view! { <p class="mh-player-card-detail">{ov}</p> })}

                                    {progress_ratio_val.map(|ratio| {
                                        let right_label = move || -> Option<String> {
                                            let _ = resume_clock_tick.get();
                                            let dur = runtime_secs?;
                                            let left = format!(
                                                "{} left",
                                                format_remaining(resume_secs, dur)
                                                    .trim_start_matches(MINUS)
                                            );
                                            Some(match format_end_clock(
                                                resume_secs,
                                                dur,
                                                controller.playback_rate.get(),
                                                js_sys::Date::now(),
                                            ) {
                                                Some(clock) => format!("{left} · Ends at {clock}"),
                                                None => left,
                                            })
                                        };
                                        view! {
                                            <div class="mh-player-resume-progress">
                                                <div class="mh-player-resume-track" aria-hidden="true">
                                                    <span
                                                        class="mh-player-resume-fill"
                                                        style:transform=format!("scaleX({ratio:.4})")
                                                    ></span>
                                                </div>
                                                <div class="mh-player-resume-times">
                                                    <span>{format!("{} watched", format_time(resume_secs))}</span>
                                                    {move || right_label().map(|l| view! { <span>{l}</span> })}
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
                                <div
                                    class="mh-player-card mh-player-card--autoplay"
                                    node_ref=card_ref
                                    tabindex="-1"
                                >
                                    <div class="mh-player-card-meta">
                                        {data.subtitle.map(|sub| view! { <span>{sub}</span> })}
                                        {data.official_rating.map(|r| view! { <span class="mh-player-card-badge">{r}</span> })}
                                        {data.runtime_short.map(|rt| view! { <span class="mh-player-card-badge">{rt}</span> })}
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
                        decoding="async"
                        on:error=move |_| set_if_changed(failed, true)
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
    match format_episode_code_padded(entry.season_number, entry.episode_number) {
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
    osd_visible: Memo<bool>,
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
        controller.up_next.with(|up| match up.as_ref() {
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
            None => {
                if countdown_peak.with_untracked(Option::is_some) {
                    countdown_peak.set(None);
                }
            }
        });
    });

    // Gate Up Next card mount strictly on `PlayerQueueEntry` (ignoring `countdown_secs` & `status`!)
    // so countdown ticks update only the text and GPU `scaleX` bar in place without dropping clicks.
    let up_next_entry = Memo::new(move |_| -> Option<PlayerQueueEntry> {
        if ui.repeat_one.get() || controller.status.get() == PlayerStatus::Ended {
            return None;
        }
        controller.up_next.with(|u| {
            let st = u.as_ref()?;
            (st.reason != UpNextReason::Ended).then(|| st.entry.clone())
        })
    });

    let up_next_showing = Memo::new(move |_| up_next_entry.with(Option::is_some));

    let active_skip_kind = Memo::new(move |_| -> Option<MediaSegmentKind> {
        let status = controller.status.get();
        if !matches!(
            status,
            PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
        ) {
            return None;
        }
        let kind = controller
            .active_segment
            .with(|s| s.as_ref().map(|x| x.kind))?;
        // When the Up Next card is showing, "Play now" supersedes "Skip credits".
        if kind == MediaSegmentKind::Outro && up_next_showing.get() {
            return None;
        }
        Some(kind)
    });

    let countdown_secs = Memo::new(move |_| {
        controller
            .up_next
            .with(|u| u.as_ref().and_then(|st| st.countdown_secs))
    });
    let is_paused = Memo::new(move |_| controller.status.get() == PlayerStatus::Paused);
    let countdown_ratio = Memo::new(move |_| -> Option<f64> {
        let secs = countdown_secs.get()?;
        let entry_id = up_next_entry.with(|e| e.as_ref().map(|x| x.id.clone()))?;
        let peak = countdown_peak.with(|slot| {
            slot.as_ref()
                .filter(|(id, _)| *id == entry_id)
                .map_or(secs.max(1), |(_, p)| (*p).max(1))
        });
        Some((f64::from(secs) / f64::from(peak)).clamp(0.0, 1.0))
    });

    view! {
        <div
            class="mh-player-corner-stack"
            data-osd-visible=move || bool_attr(osd_visible.get())
            data-has-panel=move || bool_attr(ui.active_panel.get().is_some())
            data-menu-open=move || bool_attr(ui.active_menu.get().is_some())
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
                set_if_changed(ui.pointer_down_in_chrome, true);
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
            <Show when=move || active_skip_kind.get().is_some()>
                <button
                    id="mhp-btn-skip-segment"
                    type="button"
                    class="mh-player-skip-btn"
                    aria-label=move || {
                        active_skip_kind
                            .get()
                            .map_or("Skip segment", segment_skip_label)
                    }
                    on:click=move |ev: MouseEvent| {
                        if ev.detail() > 0 && js_sys::Date::now() < skip_ignored_until.get_value() {
                            return;
                        }
                        let kind_name = active_skip_kind
                            .get_untracked()
                            .map_or("Segment", segment_kind_label);
                        controller.skip_segment();
                        ui.show_feedback(FeedbackSide::Right, format!("Skipped {kind_name}"), false);
                        ui.announce(format!("Skipped {kind_name}"));
                        // The button goes away with the segment, so focus moves to the stage
                        // for keyboard and pointer alike (as Esc does).
                        set_if_changed(ui.focus_in_osd, false);
                        ui.focus_stage();
                        reveal_after(&ev);
                    }
                >
                    <span>
                        {move || {
                            active_skip_kind
                                .get()
                                .map_or("Skip segment", segment_skip_label)
                        }}
                    </span>
                    <Icon name=IconName::SkipForward class="af-icon--sm" />
                    <kbd class="mh-player-skip-kbd" aria-hidden="true">"S"</kbd>
                </button>
            </Show>

            {move || {
                let entry = up_next_entry.get()?;
                let eyebrow = up_next_eyebrow(&entry);
                let title = entry.title.clone();
                Some(view! {
                    <aside class="mh-player-upnext" aria-label="Up next">
                        <div class="mh-player-upnext-top">
                            <UpNextThumb entry=entry />
                            <div class="mh-player-upnext-copy">
                                <span class="mh-player-upnext-eyebrow">{eyebrow}</span>
                                <h2 class="mh-player-upnext-title">{title}</h2>
                                <Show when=move || countdown_secs.get().is_some()>
                                    <span class="mh-player-upnext-count">
                                        {move || {
                                            let secs = countdown_secs.get().unwrap_or(0);
                                            if is_paused.get() {
                                                format!("Paused · {secs} s left")
                                            } else {
                                                format!("Starting in {secs} s")
                                            }
                                        }}
                                    </span>
                                </Show>
                            </div>
                        </div>
                        <Show when=move || countdown_ratio.get().is_some()>
                            <div class="mh-player-upnext-track" aria-hidden="true">
                                <span
                                    class="mh-player-upnext-fill"
                                    style:transform=move || {
                                        format!("scaleX({:.4})", countdown_ratio.get().unwrap_or(0.0))
                                    }
                                ></span>
                            </div>
                        </Show>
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
                                    set_if_changed(ui.focus_in_osd, false);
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

    let ended = Memo::new(move |_| controller.status.get() == PlayerStatus::Ended);
    // Gate EndCard's Up Next card strictly on `PlayerQueueEntry` (ignoring `countdown_secs` ticks!)
    let end_up_next_entry = Memo::new(move |_| -> Option<PlayerQueueEntry> {
        if !ended.get() {
            return None;
        }
        controller
            .up_next
            .with(|u| u.as_ref().map(|st| st.entry.clone()))
    });
    let current_meta = Memo::new(move |_| -> (String, Option<String>) {
        controller.item.with(|opt| match opt.as_ref() {
            Some(resp) => (resp.item.title.clone(), format_item_subtitle(&resp.item)),
            None => (String::new(), None),
        })
    });

    // Favorite / Watched toggles on both end cards (not for Live TV or before the item loads).
    let can_toggle_userdata =
        Memo::new(move |_| !controller.is_live.get() && controller.item.with(Option::is_some));
    let render_userdata_toggles = move || {
        can_toggle_userdata.get().then(|| {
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

    // Move focus to primary CTA on entering Ended and also when cancelling Up Next swaps the card.
    Effect::new(move |_| {
        let is_ended = ended.get();
        let _has_up_next = end_up_next_entry.with(Option::is_some);
        if is_ended {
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
        <Show when=move || ended.get()>
            <section class="mh-player-stage-overlay" aria-label="Playback ended">
                <div class="mh-player-backdrop-scrim" aria-hidden="true"></div>
                <Show when=move || end_up_next_entry.with(Option::is_some)>
                    <div class="mh-player-overlay-top">
                        <button
                            type="button"
                            class="mh-player-bar-btn mh-player-overlay-back"
                            aria-label="Back"
                            on:click=move |_| exit_watch(controller)
                        >
                            <Icon name=IconName::ArrowLeft />
                            <span>"Back"</span>
                        </button>
                    </div>
                </Show>

                <div class="mh-player-stage-scroll af-v2-scroll">
                    {move || {
                        let (title, subtitle) = current_meta.get();
                        match end_up_next_entry.get() {
                            Some(entry) => {
                                let eyebrow = up_next_eyebrow(&entry);
                                let next_title = entry.title.clone();
                                let runtime = entry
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
                                        {render_userdata_toggles}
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
                                        {render_userdata_toggles}
                                    </div>
                                }
                                .into_any()
                            }
                        }
                    }}
                </div>
            </section>
        </Show>
    }
}

#[component]
pub fn ErrorOverlay(controller: PlayerController, ui: UiState) -> impl IntoView {
    let section_ref = NodeRef::<leptos::html::Section>::new();
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let is_offline = RwSignal::new(is_navigator_offline());

    let offline_handle = window_event_listener(leptos::ev::offline, move |_| {
        set_if_changed(is_offline, true);
    });
    let online_handle = window_event_listener(leptos::ev::online, move |_| {
        set_if_changed(is_offline, false);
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
            set_if_changed(is_offline, is_navigator_offline());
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
                let sub = format_item_subtitle(item).filter(|s| s != t);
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
    osd_visible: Memo<bool>,
) -> impl IntoView {
    let stats_visible = Memo::new(move |_| {
        ui.stats_open.get()
            && !matches!(
                controller.status.get(),
                PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error
            )
    });

    // Fine-grained Memos reading via `.with(...)` (zero full struct clones, zero 4 Hz teardowns).
    let playback_val = Memo::new(move |_| {
        let (engine, server_method) = controller.stats.with(|st| {
            (
                st.engine.trim().to_string(),
                st.server.as_ref().map(|s| s.play_method),
            )
        });
        let play_method = server_method
            .or_else(|| {
                controller
                    .session
                    .with(|s| s.as_ref().map(|x| x.play_method))
            })
            .unwrap_or_default();
        let method_label = play_method.label();
        if engine.is_empty() {
            method_label.to_string()
        } else if engine.eq_ignore_ascii_case("direct")
            && method_label.to_ascii_lowercase().starts_with("direct")
        {
            // Deduplicate "Direct · Direct Play" -> "Direct Play".
            method_label.to_string()
        } else {
            format!("{engine} · {method_label}")
        }
    });

    let container_val = Memo::new(move |_| {
        controller
            .stats
            .with(|st| {
                st.server
                    .as_ref()
                    .and_then(|s| s.transcoding.as_ref())
                    .and_then(|t| t.container.as_deref())
                    .map(str::to_ascii_uppercase)
            })
            .or_else(|| {
                controller.session.with(|s| {
                    s.as_ref()
                        .and_then(|x| x.container.as_deref())
                        .map(str::to_ascii_uppercase)
                })
            })
            .unwrap_or_else(|| "—".to_string())
    });

    let video_val = Memo::new(move |_| {
        let mut text = controller.session.with(|s| {
            let Some(v) = s.as_ref().and_then(|x| x.video.as_ref()) else {
                return String::new();
            };
            let src_codec = v.codec.as_deref().map(str::to_ascii_uppercase);
            let src_profile = v.profile.as_deref();
            let src_range = v
                .video_range_type
                .as_deref()
                .or(v.video_range.as_deref())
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
            parts.join(" · ")
        });
        controller.stats.with(|st| {
            if let Some(tc) = st.server.as_ref().and_then(|s| s.transcoding.as_ref()) {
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
        });
        if text.is_empty() {
            "—".to_string()
        } else {
            text
        }
    });

    let audio_val = Memo::new(move |_| {
        let selected_audio = controller.selected_audio.get();
        let mut text = controller.session.with(|s| {
            let track = s.as_ref().and_then(|x| {
                selected_audio
                    .and_then(|idx| x.audio_tracks.iter().find(|t| t.index == idx))
                    .or_else(|| x.audio_tracks.first())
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
            base.join(" · ")
        });
        controller.stats.with(|st| {
            if let Some(tc) = st.server.as_ref().and_then(|s| s.transcoding.as_ref()) {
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
        });
        if text.is_empty() {
            "—".to_string()
        } else {
            text
        }
    });

    let resolution_val = Memo::new(move |_| {
        let (tc_dims, tc_fps) = controller.stats.with(|st| {
            let tc = st.server.as_ref().and_then(|s| s.transcoding.as_ref());
            (
                tc.and_then(|t| t.width.zip(t.height)),
                tc.and_then(|t| t.framerate),
            )
        });
        let (src_dims, src_fps) = controller.session.with(|s| {
            let v = s.as_ref().and_then(|x| x.video.as_ref());
            (
                v.and_then(|v| v.width.zip(v.height)),
                v.and_then(|v| v.frame_rate),
            )
        });
        let dims = tc_dims.or(src_dims);
        let fps = tc_fps.or(src_fps);
        match (dims, fps) {
            (Some((w, h)), Some(f)) if f.is_finite() && f > 0.0 => {
                format!("{w}×{h} @ {f:.2} fps")
            }
            (Some((w, h)), _) => format!("{w}×{h}"),
            _ => "—".to_string(),
        }
    });

    let decoded_val = Memo::new(move |_| {
        controller
            .stats
            .with(|st| st.video_resolution)
            .or_else(|| controller.video_size.get())
            .map(|(w, h)| format!("{w}×{h}"))
            .unwrap_or_else(|| "—".to_string())
    });

    let current_level = Memo::new(move |_| controller.stats.with(|st| st.current_level.clone()));

    let bitrate_val = Memo::new(move |_| {
        controller
            .stats
            .with(|st| {
                st.server
                    .as_ref()
                    .and_then(|s| s.transcoding.as_ref())
                    .and_then(|t| t.bitrate)
            })
            .or_else(|| {
                controller
                    .session
                    .with(|s| s.as_ref().and_then(|x| x.bitrate))
            })
            .map(format_bitrate)
            .unwrap_or_else(|| "—".to_string())
    });

    let reasons_text = Memo::new(move |_| -> Option<String> {
        let list = controller
            .stats
            .with(|st| {
                st.server
                    .as_ref()
                    .and_then(|s| s.transcoding.as_ref())
                    .map(|t| t.transcode_reasons.as_slice())
                    .filter(|r| !r.is_empty())
                    .map(|r| {
                        r.iter()
                            .map(|item| crate::api::humanize_transcode_reason(item))
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                    })
            })
            .or_else(|| {
                controller.session.with(|s| {
                    s.as_ref()
                        .map(|x| x.transcode_reasons.as_slice())
                        .filter(|r| !r.is_empty())
                        .map(|r| {
                            r.iter()
                                .map(|item| crate::api::humanize_transcode_reason(item))
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                        })
                })
            })
            .unwrap_or_default();
        (!list.is_empty()).then(|| list.join("; "))
    });

    let hw_accel = Memo::new(move |_| {
        controller.stats.with(|st| {
            st.server
                .as_ref()
                .and_then(|s| s.transcoding.as_ref())
                .and_then(|t| t.hardware_acceleration.as_deref())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_ascii_uppercase)
        })
    });

    let transcode_pct = Memo::new(move |_| {
        controller.stats.with(|st| {
            st.server
                .as_ref()
                .and_then(|s| s.transcoding.as_ref())
                .and_then(|t| t.completion_percentage)
                .filter(|p| p.is_finite())
                .map(|p| format!("{:.0}%", p.clamp(0.0, 100.0)))
        })
    });

    let frames_val = Memo::new(move |_| {
        controller
            .stats
            .with(|st| format!("{} / {}", st.dropped_frames, st.total_frames))
    });

    let buffer_val = Memo::new(move |_| {
        controller
            .stats
            .with(|st| format!("{:.1} s", st.buffer_ahead_secs.max(0.0)))
    });

    // Omit Bandwidth row entirely when no estimate is available (e.g. direct progressive play).
    let bandwidth_val = Memo::new(move |_| {
        controller.stats.with(|st| {
            st.bandwidth_estimate_bps
                .filter(|b| b.is_finite() && *b > 0.0)
                .map(format_bitrate_f64)
        })
    });

    view! {
        <Show when=move || stats_visible.get()>
            <section
                id="mhp-stats-panel"
                class="mh-player-stats"
                role="region"
                aria-label="Playback info"
                data-osd-visible=move || bool_attr(osd_visible.get())
                on:pointerdown=move |_ev: PointerEvent| {
                    set_if_changed(ui.pointer_down_in_chrome, true);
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
                            set_if_changed(ui.focus_in_osd, false);
                            ui.focus_stage();
                        }
                    >
                        <Icon name=IconName::X class="af-icon--sm" />
                    </button>
                </div>
                <dl class="mh-player-stats-grid af-v2-scroll">
                    <dt>"Playback"</dt><dd>{move || playback_val.get()}</dd>
                    <dt>"Container"</dt><dd>{move || container_val.get()}</dd>
                    <dt>"Video"</dt><dd>{move || video_val.get()}</dd>
                    <dt>"Audio"</dt><dd>{move || audio_val.get()}</dd>
                    <dt>"Stream"</dt><dd>{move || resolution_val.get()}</dd>
                    <dt>"Decoded"</dt><dd>{move || decoded_val.get()}</dd>
                    <Show when=move || current_level.with(Option::is_some)>
                        <dt>"Rendition"</dt><dd>{move || current_level.get().unwrap_or_default()}</dd>
                    </Show>
                    <dt>"Bitrate"</dt><dd>{move || bitrate_val.get()}</dd>
                    <Show when=move || reasons_text.with(Option::is_some)>
                        <dt>"Reason"</dt>
                        <dd class="mh-player-stats-prose">
                            {move || reasons_text.get().unwrap_or_default()}
                        </dd>
                    </Show>
                    <Show when=move || hw_accel.with(Option::is_some)>
                        <dt>"Hardware"</dt><dd>{move || hw_accel.get().unwrap_or_default()}</dd>
                    </Show>
                    <Show when=move || transcode_pct.with(Option::is_some)>
                        <dt>"Transcode"</dt><dd>{move || transcode_pct.get().unwrap_or_default()}</dd>
                    </Show>
                    <dt>"Dropped"</dt><dd>{move || frames_val.get()}</dd>
                    <dt>"Buffer"</dt><dd>{move || buffer_val.get()}</dd>
                    <Show when=move || bandwidth_val.with(Option::is_some)>
                        <dt>"Bandwidth"</dt><dd>{move || bandwidth_val.get().unwrap_or_default()}</dd>
                    </Show>
                </dl>
            </section>
        </Show>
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

    // Fine-grained Memos so unrelated pref updates (like dragging volume) never rebuild the modal.
    let skip_back_secs = Memo::new(move |_| controller.prefs.with(|p| p.skip_back_secs));
    let skip_forward_secs = Memo::new(move |_| controller.prefs.with(|p| p.skip_forward_secs));
    let is_live = Memo::new(move |_| controller.is_live.get());

    let static_row = |keys: &'static [&'static str], desc: &'static str| {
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

    view! {
        <Show when=move || ui.shortcuts_open.get()>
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
                            {static_row(&["Space", "K"], "Play or pause")}
                            <div class="mh-player-shortcut-row">
                                <span class="mh-player-shortcut-desc">
                                    {move || format!("Back {} s (Shift: larger)", skip_back_secs.get())}
                                </span>
                                <span class="mh-player-shortcut-keys">
                                    <kbd class="mh-player-kbd">"←"</kbd>
                                    <span class="mh-player-shortcut-or">"/"</span>
                                    <kbd class="mh-player-kbd">"J"</kbd>
                                </span>
                            </div>
                            <div class="mh-player-shortcut-row">
                                <span class="mh-player-shortcut-desc">
                                    {move || format!("Forward {} s (Shift: larger)", skip_forward_secs.get())}
                                </span>
                                <span class="mh-player-shortcut-keys">
                                    <kbd class="mh-player-kbd">"→"</kbd>
                                    <span class="mh-player-shortcut-or">"/"</span>
                                    <kbd class="mh-player-kbd">"L"</kbd>
                                </span>
                            </div>
                            {static_row(&["PgDn", "PgUp"], "Previous / next chapter (slider: ±60 s)")}
                            {static_row(&[",", "."], "Step frame while paused")}
                            {static_row(&["<", ">"], "Slower or faster")}
                            {static_row(&["0–9"], "Jump to 0–90%")}
                            {move || {
                                if is_live.get() {
                                    static_row(&["End"], "Jump to live when behind").into_any()
                                } else {
                                    static_row(&["Home", "End"], "Start or end").into_any()
                                }
                            }}
                            {static_row(&["N"], "Next episode or channel")}
                            {static_row(&["Shift+P"], "Previous episode or channel")}
                            {static_row(&["S"], "Skip active segment")}
                        </div>

                        <div class="mh-player-shortcut-col">
                            <h3 class="mh-player-shortcut-group">"Audio & subtitles"</h3>
                            {static_row(&["↑", "↓"], "Volume up or down 5%")}
                            {static_row(&["M"], "Mute or unmute")}
                            {static_row(&["C"], "Cycle subtitles")}
                            <div class="mh-player-shortcut-row">
                                <span class="mh-player-shortcut-desc">
                                    {format!("Subtitle offset {MINUS}0.1 s / +0.1 s")}
                                </span>
                                <span class="mh-player-shortcut-keys">
                                    <kbd class="mh-player-kbd">"G"</kbd>
                                    <span class="mh-player-shortcut-or">"/"</span>
                                    <kbd class="mh-player-kbd">"H"</kbd>
                                </span>
                            </div>
                            {static_row(&["A"], "Cycle audio track")}

                            <h3 class="mh-player-shortcut-group mh-player-shortcut-group--spaced">
                                "View & tools"
                            </h3>
                            {static_row(&["F"], "Fullscreen")}
                            {static_row(&["P"], "Picture in Picture")}
                            {static_row(&["I"], "Playback info")}
                            {static_row(&["?"], "Keyboard shortcuts")}
                            {static_row(&["Esc"], "Close menu or exit fullscreen")}
                        </div>
                    </div>
                </div>
            </div>
        </Show>
    }
}
