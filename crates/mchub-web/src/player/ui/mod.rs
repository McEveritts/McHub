//! Native video player UI (`PlayerSurface`).
//!
//! Reads reactive signals and invokes commands exclusively on [`PlayerController`]; never touches
//! `<video>`, hls.js, jassub, or libbitsub directly. The core media DOM nodes (`root`, `video`,
//! `ass_canvas`, `bitmap_canvas`) stay mounted for the entire lifetime of the surface and are
//! handed to [`PlayerController::attach`] exactly once after initial mount.

mod controls;
mod format;
mod keyboard;
mod menus;
mod overlays;
mod panels;
mod seek_bar;
mod state;
mod subtitles;

use std::cell::Cell;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use web_sys::PointerEvent;

use crate::api::event_within;
use crate::player::{PlayerController, PlayerDom, PlayerStatus};

use self::controls::{BottomBar, CenterStageHud, TopBar};
use self::format::aspect_attr;
use self::keyboard::install_keyboard_shortcuts;
use self::menus::PlayerMenuHost;
use self::overlays::{
    CornerActionStack, EndCardOverlay, ErrorOverlay, ResumeOverlay, ShortcutsModal, StatsPanel,
};
use self::panels::PlayerPanelHost;
use self::state::UiState;
use self::subtitles::SubtitleOverlay;

const MOUSE_CLICK_DELAY_MS: u32 = 190;
const TOUCH_DOUBLE_TAP_MS: f64 = 290.0;
const TOUCH_SINGLE_TAP_DELAY_MS: u32 = 260;

#[derive(Clone, Copy, PartialEq, Eq)]
enum StageThird {
    Left,
    Center,
    Right,
}

#[component]
pub fn PlayerSurface(controller: PlayerController) -> impl IntoView {
    let root_ref = NodeRef::<leptos::html::Div>::new();
    let video_ref = NodeRef::<leptos::html::Video>::new();
    let ass_ref = NodeRef::<leptos::html::Canvas>::new();
    let bitmap_ref = NodeRef::<leptos::html::Canvas>::new();
    let hit_ref = NodeRef::<leptos::html::Div>::new();

    let ui = UiState::new(root_ref);

    // The engine polls server stats (§4.4) only while the Playback info panel is visible.
    Effect::new(move |_| {
        let open = ui.stats_open.get();
        controller.set_stats_open(open);
    });

    // Hand the four persistent media nodes to the controller exactly once after mount.
    Effect::new(move |attached: Option<bool>| {
        if attached == Some(true) {
            return true;
        }
        match (
            root_ref.get(),
            video_ref.get(),
            ass_ref.get(),
            bitmap_ref.get(),
        ) {
            (Some(root), Some(video), Some(ass_canvas), Some(bitmap_canvas)) => {
                controller.attach(PlayerDom {
                    root: root.into(),
                    video,
                    ass_canvas,
                    bitmap_canvas,
                });
                true
            }
            _ => false,
        }
    });

    // Keep the OSD responsive to playback lifecycle transitions.
    Effect::new(move |_| match controller.status.get() {
        PlayerStatus::Playing => ui.bump_osd(controller),
        PlayerStatus::Paused
        | PlayerStatus::Buffering
        | PlayerStatus::Loading
        | PlayerStatus::Negotiating
        | PlayerStatus::LoadingItem => {
            ui.osd_visible.set(true);
        }
        PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error => {
            ui.dismiss_overlays_quietly();
            ui.seek_feedback.set(None);
            ui.osd_visible.set(true);
        }
        PlayerStatus::Idle => {}
    });

    // Clear anchored menus when switching to another episode or channel.
    Effect::new(move |prev_id: Option<Option<String>>| {
        let next_id = controller.requested_item_id.get();
        if prev_id.is_some_and(|p| p != next_id) {
            ui.active_menu.set(None);
        }
        next_id
    });

    install_keyboard_shortcuts(controller, ui);

    // Dismiss floating menus or compact sheets when clicking outside their containers.
    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev: PointerEvent| {
        if ui.active_menu.get_untracked().is_some()
            && !event_within(&ev, ".mh-player-menu")
            && !event_within(&ev, "#mhp-btn-cc")
            && !event_within(&ev, "#mhp-btn-audio")
            && !event_within(&ev, "#mhp-btn-settings")
            && !event_within(&ev, ".mh-player-rate-pill")
        {
            ui.dismiss_overlays_quietly();
        }
    });
    on_cleanup(move || outside_handle.remove());

    let last_pointer_xy = StoredValue::new_local(Cell::new((i32::MIN, i32::MIN)));
    let mouse_click_seq = RwSignal::new(0u64);
    let touch_tap_seq = RwSignal::new(0u64);
    let last_touch_tap = StoredValue::new_local(Cell::new(Option::<(f64, StageThird)>::None));

    let on_root_pointer_move = move |ev: PointerEvent| {
        if ev.pointer_type() == "touch" {
            return;
        }
        let xy = (ev.client_x(), ev.client_y());
        let moved = last_pointer_xy.with_value(|cell| {
            if cell.get() == xy {
                false
            } else {
                cell.set(xy);
                true
            }
        });
        if moved {
            ui.bump_osd(controller);
        }
    };

    let on_root_pointer_leave = move |ev: PointerEvent| {
        if ev.pointer_type() == "mouse" {
            ui.pointer_in_chrome.set(false);
            if controller.status.get_untracked() == PlayerStatus::Playing {
                ui.bump_osd(controller);
            }
        }
    };

    let stage_third = move |client_x: i32| -> StageThird {
        let Some(el) = hit_ref.get_untracked() else {
            return StageThird::Center;
        };
        let rect = el.get_bounding_client_rect();
        if rect.width() <= 0.0 {
            return StageThird::Center;
        }
        let rel = (f64::from(client_x) - rect.left()) / rect.width();
        if rel < 1.0 / 3.0 {
            StageThird::Left
        } else if rel > 2.0 / 3.0 {
            StageThird::Right
        } else {
            StageThird::Center
        }
    };

    let on_stage_pointer_up = move |ev: PointerEvent| {
        if ev.pointer_type() != "touch" {
            return;
        }
        if ui.active_menu.get_untracked().is_some()
            || ui.active_panel.get_untracked().is_some()
            || ui.shortcuts_open.get_untracked()
        {
            ui.dismiss_overlays_quietly();
            last_touch_tap.with_value(|c| c.set(None));
            return;
        }
        let now = js_sys::Date::now();
        let third = stage_third(ev.client_x());
        let prev = last_touch_tap.with_value(Cell::get);
        let can_seek = !controller.is_live.get_untracked()
            && controller
                .session
                .with_untracked(|s| s.as_ref().is_some_and(|x| x.can_seek));

        if let Some((prev_ms, prev_third)) = prev {
            if now - prev_ms <= TOUCH_DOUBLE_TAP_MS
                && prev_third == third
                && third != StageThird::Center
                && can_seek
            {
                touch_tap_seq.update(|s| *s = s.wrapping_add(1));
                last_touch_tap.with_value(|c| c.set(Some((now, third))));
                let prefs = controller.prefs.get_untracked();
                let delta = if third == StageThird::Left {
                    -i64::from(prefs.skip_back_secs)
                } else {
                    i64::from(prefs.skip_forward_secs)
                };
                controller.seek_by(delta as f64);
                ui.show_seek_delta(delta, true);
                ui.announce(if delta < 0 {
                    format!("Back {} seconds", delta.unsigned_abs())
                } else {
                    format!("Forward {delta} seconds")
                });
                return;
            }
        }

        last_touch_tap.with_value(|c| c.set(Some((now, third))));
        let seq = touch_tap_seq.get_untracked().wrapping_add(1);
        touch_tap_seq.set(seq);
        Timeout::new(TOUCH_SINGLE_TAP_DELAY_MS, move || {
            if touch_tap_seq.try_get_untracked() == Some(seq) {
                last_touch_tap.try_with_value(|c| c.set(None));
                ui.toggle_osd(controller);
            }
        })
        .forget();
    };

    let on_stage_click = move |ev: web_sys::MouseEvent| {
        if ev.button() != 0 {
            return;
        }
        // Ignore synthetic mouse clicks that immediately follow a touch interaction.
        let recent_touch = last_touch_tap.with_value(|c| {
            c.get()
                .is_some_and(|(ms, _)| js_sys::Date::now() - ms < 600.0)
        });
        if recent_touch {
            return;
        }
        if ui.active_menu.get_untracked().is_some()
            || ui.active_panel.get_untracked().is_some()
            || ui.shortcuts_open.get_untracked()
        {
            ui.dismiss_overlays_quietly();
            ui.focus_stage();
            return;
        }
        // Moving focus onto the stage lets the OSD auto-hide cleanly once playback resumes.
        ui.focus_in_osd.set(false);
        ui.focus_stage();

        let seq = mouse_click_seq.get_untracked().wrapping_add(1);
        mouse_click_seq.set(seq);
        Timeout::new(MOUSE_CLICK_DELAY_MS, move || {
            if mouse_click_seq.try_get_untracked() == Some(seq) {
                controller.toggle_play();
                ui.bump_osd(controller);
            }
        })
        .forget();
    };

    let on_stage_dblclick = move |_| {
        mouse_click_seq.update(|s| *s = s.wrapping_add(1));
        controller.toggle_fullscreen();
        ui.bump_osd(controller);
    };

    let stage_takes_over = Memo::new(move |_| {
        matches!(
            controller.status.get(),
            PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error
        )
    });

    let top_visible =
        Signal::derive(move || !stage_takes_over.get() && ui.chrome_visible(controller));
    let bottom_visible = Signal::derive(move || {
        !stage_takes_over.get()
            && matches!(
                controller.status.get(),
                PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
            )
            && ui.chrome_visible(controller)
    });
    let idle_cursor = Memo::new(move |_| {
        !stage_takes_over.get()
            && controller.status.get() == PlayerStatus::Playing
            && !ui.chrome_visible(controller)
    });

    view! {
        <div
            class=move || {
                if idle_cursor.get() {
                    "mh-player mh-player--idle"
                } else {
                    "mh-player"
                }
            }
            node_ref=root_ref
            tabindex="-1"
            data-panel-open=move || ui.active_panel.get().is_some().to_string()
            data-fullscreen=move || controller.fullscreen.get().to_string()
            on:pointermove=on_root_pointer_move
            on:pointerleave=on_root_pointer_leave
        >
            <video
                class="mh-player-video"
                node_ref=video_ref
                playsinline=true
                data-aspect=move || aspect_attr(controller.aspect.get())
            ></video>
            <canvas class="mh-player-ass" node_ref=ass_ref aria-hidden="true"></canvas>
            <canvas class="mh-player-bitmap" node_ref=bitmap_ref aria-hidden="true"></canvas>

            <div
                class="mh-player-stage-hit"
                node_ref=hit_ref
                aria-hidden="true"
                on:pointerup=on_stage_pointer_up
                on:click=on_stage_click
                on:dblclick=on_stage_dblclick
            ></div>

            <SubtitleOverlay controller=controller ui=ui />
            <CenterStageHud controller=controller ui=ui visible=top_visible />
            <TopBar controller=controller ui=ui visible=top_visible />
            <StatsPanel controller=controller ui=ui osd_visible=top_visible />
            <CornerActionStack controller=controller ui=ui osd_visible=bottom_visible />
            <BottomBar controller=controller ui=ui visible=bottom_visible />

            <ResumeOverlay controller=controller />
            <EndCardOverlay controller=controller />
            <ErrorOverlay controller=controller />

            <PlayerMenuHost controller=controller ui=ui />
            <PlayerPanelHost controller=controller ui=ui />
            <ShortcutsModal controller=controller ui=ui />

            <div class="af-sr-only" aria-live="polite" aria-atomic="true">
                <span>{move || ui.announce_a.get()}</span>
            </div>
            <div class="af-sr-only" aria-live="polite" aria-atomic="true">
                <span>{move || ui.announce_b.get()}</span>
            </div>
        </div>
    }
}
