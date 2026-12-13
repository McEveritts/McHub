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
use mchub_models::MediaKind;
use web_sys::PointerEvent;

use crate::api::event_within;
use crate::player::{PlayerController, PlayerDom, PlayerStatus, SleepTimerMode};

use self::controls::{BottomBar, CenterStageHud, TopBar};
use self::format::aspect_attr;
use self::keyboard::install_keyboard_shortcuts;
use self::menus::PlayerMenuHost;
use self::overlays::{
    CornerActionStack, EndCardOverlay, ErrorOverlay, ResumeOverlay, ShortcutsModal, StatsPanel,
};
use self::panels::PlayerPanelHost;
use self::state::{
    active_element_is_focus_visible, bool_attr, set_if_changed, FeedbackSide, PlayerPanel, UiState,
};
use self::subtitles::SubtitleOverlay;

pub(super) use self::state::is_compact_viewport;
pub(crate) use self::state::leave_media_modes;

const MOUSE_CLICK_DELAY_MS: u32 = 190;
const TOUCH_DOUBLE_TAP_MS: f64 = 290.0;
const TOUCH_SINGLE_TAP_DELAY_MS: u32 = 260;
const RECENT_TOUCH_GUARD_MS: f64 = 700.0;
const MENU_KEEP_OPEN_SELECTOR: &str = ".mh-player-menu, #mhp-btn-cc, #mhp-btn-audio, \
     #mhp-btn-settings, .mh-player-rate-pill, .mh-player-sleep-pill";

#[derive(Clone, Copy, PartialEq, Eq)]
enum StageThird {
    Left,
    Center,
    Right,
}

/// Where the mouse click sequence under way (the clicks a double click is made of) began.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClickRun {
    /// Elsewhere: on the link that opened the player, or on Skip as it went away. Its later
    /// clicks on the stage are ignored.
    Elsewhere,
    /// On the stage, closing a menu or sheet: later clicks act one by one, without fullscreen.
    ClosedOverlay,
    /// On the empty stage: a double click toggles fullscreen.
    Stage,
}

#[component]
pub fn PlayerSurface(controller: PlayerController) -> impl IntoView {
    let root_ref = NodeRef::<leptos::html::Div>::new();
    let video_ref = NodeRef::<leptos::html::Video>::new();
    let ass_ref = NodeRef::<leptos::html::Canvas>::new();
    let bitmap_ref = NodeRef::<leptos::html::Canvas>::new();
    let hit_ref = NodeRef::<leptos::html::Div>::new();

    let ui = UiState::new(root_ref);

    // Keep `document.title` reflecting the current item while on `/watch` and restore on leave.
    let initial_doc_title = web_sys::window()
        .and_then(|w| w.document())
        .map(|d| d.title())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "McHub".to_string());
    Effect::new(move |_| {
        let next_title = controller.item.with(|opt| match opt.as_ref() {
            Some(resp) => {
                let title = resp.item.title.trim();
                let series = resp
                    .item
                    .series_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != title);
                match (title.is_empty(), series) {
                    (false, Some(s)) => format!("{title} · {s} — McHub"),
                    (false, None) => format!("{title} — McHub"),
                    (true, _) => "McHub".to_string(),
                }
            }
            None => "McHub".to_string(),
        });
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            doc.set_title(&next_title);
        }
    });
    on_cleanup(move || {
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            doc.set_title(&initial_doc_title);
        }
    });

    // Keep `ui.compact_viewport` synced with CSS viewport classes via MediaQueryList "change"
    // so resizing only runs when crossing the breakpoint instead of every pixel.
    let mql_listener = web_sys::window()
        .and_then(|w| {
            w.match_media("(max-width: 959px), (max-height: 520px)")
                .ok()
                .flatten()
        })
        .map(|mql| {
            set_if_changed(ui.compact_viewport, mql.matches());
            let mql_cb = mql.clone();
            let target: &web_sys::EventTarget = mql.as_ref();
            gloo_events::EventListener::new(target, "change", move |_| {
                set_if_changed(ui.compact_viewport, mql_cb.matches());
            })
        });
    let mql_holder = StoredValue::new_local(mql_listener);
    on_cleanup(move || {
        let _ = mql_holder.try_update_value(|slot| slot.take());
    });

    // The engine polls server stats (§4.4) only while the Playback info panel is visible
    // and not hidden by a full-stage overlay.
    Effect::new(move |_| {
        let status = controller.status.get();
        let open = ui.stats_open.get()
            && !matches!(
                status,
                PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error
            );
        controller.set_stats_open(open);
    });

    // Closing Playback info removes its focused close button, and on compact landscape the dock
    // Play button that only shows beside it; opening it there hides the centre row instead.
    // Either way, don't leave keyboard focus on <body> or a hidden button.
    Effect::new(move |prev: Option<bool>| {
        let open = ui.stats_open.get();
        if prev.is_some_and(|was| was != open) {
            ui.rescue_focus_soon(controller);
        }
        open
    });

    // Skip, Up Next, and Go live also leave on their own (the S or End shortcut, the segment or
    // countdown ending, catching up to live), taking a focused button with them.
    Effect::new(move |prev: Option<(bool, bool, bool)>| {
        let shown = (
            controller.active_segment.with(Option::is_some),
            controller.up_next.with(Option::is_some),
            controller.behind_live.get(),
        );
        if let Some(was) = prev {
            if (was.0 && !shown.0) || (was.1 && !shown.1) || (was.2 && !shown.2) {
                ui.rescue_focus_soon(controller);
            }
        }
        shown
    });

    // Surface async controller notices (favorite/played updates, sleep timer expiry,
    // subtitle refresh) in both the polite screen-reader live region and OSD feedback chip.
    Effect::new(move |prev_seq: Option<u64>| {
        let current = controller.notice.get();
        let Some((seq, msg, is_error)) = current else {
            return prev_seq.unwrap_or(0);
        };
        if prev_seq == Some(seq) {
            return seq;
        }
        ui.announce(msg.clone());
        ui.show_feedback(FeedbackSide::Center, msg.clone(), false);
        if is_error {
            if let Some(ctx) = use_context::<crate::AppContext>() {
                ctx.show_toast("bad", msg);
            }
        }
        seq
    });

    // Hydrate favorite/watched signals when a new item loads (covers demo preview items too).
    Effect::new(move |prev_id: Option<String>| {
        let next = controller.item.with(|opt| {
            opt.as_ref()
                .map(|r| (r.item.id.clone(), r.item.is_favorite, r.item.played))
        });
        match next {
            Some((id, fav, played)) if prev_id.as_deref() != Some(id.as_str()) => {
                let _ = controller.is_favorite.try_set(fav);
                let _ = controller.is_played.try_set(played);
                id
            }
            Some((id, _, _)) => id,
            None => String::new(),
        }
    });

    // Announce fullscreen and PiP transitions from the authoritative controller signals.
    Effect::new(move |prev: Option<bool>| {
        let fs = controller.fullscreen.get();
        if let Some(was) = prev {
            if was != fs {
                ui.announce(if fs {
                    "Entered fullscreen"
                } else {
                    "Exited fullscreen"
                });
            }
        }
        fs
    });

    Effect::new(move |prev: Option<bool>| {
        let pip = controller.pip.get();
        if let Some(was) = prev {
            if was != pip {
                ui.announce(if pip {
                    "Entered Picture in Picture"
                } else {
                    "Exited Picture in Picture"
                });
            }
        }
        pip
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
    // Buffering behaves like Playing (spinner only; OSD is not forced on stalls).
    Effect::new(move |prev_status: Option<PlayerStatus>| {
        let status = controller.status.get();
        let is_card = |s: PlayerStatus| {
            matches!(
                s,
                PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error
            )
        };
        let has_transport =
            |s: PlayerStatus| matches!(s, PlayerStatus::Playing | PlayerStatus::Paused);
        let has_dock = |s: PlayerStatus| has_transport(s) || s == PlayerStatus::Buffering;
        // Resume, Watch again, and Try again remove their own focused button with the card.
        // Loading or buffering hides the centre transport, and loading hides the dock; either may
        // hold keyboard focus.
        if (prev_status.is_some_and(is_card) && !is_card(status))
            || (prev_status.is_some_and(has_transport) && !has_transport(status))
            || (prev_status.is_some_and(has_dock) && !has_dock(status))
        {
            ui.rescue_focus_soon(controller);
        }
        match status {
            PlayerStatus::Playing => {
                if prev_status != Some(PlayerStatus::Buffering) {
                    ui.bump_osd(controller);
                }
            }
            PlayerStatus::Buffering => {}
            PlayerStatus::Paused
            | PlayerStatus::Loading
            | PlayerStatus::Negotiating
            | PlayerStatus::LoadingItem => {
                ui.cancel_osd_timer();
                set_if_changed(ui.osd_visible, true);
            }
            PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error => {
                ui.cancel_osd_timer();
                ui.dismiss_overlays_quietly();
                ui.seek_feedback.set(None);
                ui.clear_seek_preview();
                set_if_changed(ui.seek_preview_active, false);
                set_if_changed(ui.osd_visible, true);
            }
            PlayerStatus::Idle => {}
        }
        status
    });

    // Without a keyboard lock the browser spends the first Esc on leaving fullscreen, so close
    // the top dialog or menu along with it instead of leaving it floating.
    Effect::new(move |was_fullscreen: Option<bool>| {
        let fullscreen = controller.fullscreen.get();
        if was_fullscreen == Some(true) && !fullscreen {
            if ui.shortcuts_open.get_untracked() {
                ui.close_shortcuts_for(false, Some(controller));
            } else if ui.active_menu.get_untracked().is_some() {
                ui.close_menu_for(false, Some(controller));
            }
        }
        fullscreen
    });

    // Clear ephemeral interaction state and incompatible panels when switching items.
    Effect::new(move |prev_id: Option<Option<String>>| {
        let next_id = controller.requested_item_id.get();
        if prev_id.is_some_and(|p| p != next_id) {
            ui.active_menu.set(None);
            // "Repeat this video" means this one; the next item plays normally.
            ui.repeat_one.set(false);
            set_if_changed(ui.scrubbing, false);
            ui.scrub_secs.set(None);
            ui.seek_feedback.set(None);
            ui.clear_seek_preview();
            set_if_changed(ui.seek_preview_active, false);
            if ui.active_panel.get_untracked() == Some(PlayerPanel::Chapters) {
                ui.active_panel.set(None);
            }
        }
        next_id
    });

    // Close Episodes/Channels/Chapters when the newly loaded item no longer supports them.
    // Keep Chat open across item switches.
    Effect::new(move |_| {
        controller.item.with(|opt| {
            let Some(resp) = opt.as_ref() else {
                return;
            };
            let is_live = resp.live.is_some() || resp.item.kind == MediaKind::LiveTv;
            let has_queue = !resp.episodes.is_empty();
            let incompatible = match ui.active_panel.get_untracked() {
                Some(PlayerPanel::Chapters) => resp.chapters.is_empty(),
                Some(PlayerPanel::Episodes) => is_live || !has_queue,
                Some(PlayerPanel::Channels) => !is_live || !has_queue,
                Some(PlayerPanel::Chat) | None => false,
            };
            if incompatible {
                ui.active_panel.set(None);
            }
        });
    });

    install_keyboard_shortcuts(controller, ui);

    let last_pointer_xy = StoredValue::new_local(Cell::new((i32::MIN, i32::MIN)));
    let mouse_click_seq = StoredValue::new_local(Cell::new(0u64));
    let mouse_click_timer = StoredValue::new_local(Option::<Timeout>::None);
    let click_run = StoredValue::new(ClickRun::Elsewhere);
    // Whether the first click of the sequence under way already toggled play/pause.
    let click_toggled_play = StoredValue::new(false);
    let touch_tap_seq = StoredValue::new_local(Cell::new(0u64));
    let touch_tap_timer = StoredValue::new_local(Option::<Timeout>::None);
    let last_touch_tap = StoredValue::new_local(Cell::new(Option::<(f64, StageThird)>::None));
    let last_touch_ms = StoredValue::new_local(Cell::new(0.0_f64));
    let overlay_dismissed_down = StoredValue::new_local(Cell::new(false));

    // Dismiss floating menus when clicking/tapping outside their containers.
    // Stamp `last_touch_ms` on touch pointerdown too (never reset on overlay dismissal) and
    // remember if this pointerdown already dismissed a menu so the matching pointerup/click
    // never toggles play/pause or hides the OSD.
    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev: PointerEvent| {
        if ev.pointer_type() == "touch" {
            last_touch_ms.with_value(|c| c.set(js_sys::Date::now()));
        }
        // A press anywhere else starts a new click sequence, so a double click on a button that
        // goes away under the pointer (Skip, say) can't pair with an earlier stage click.
        if !event_within(&ev, ".mh-player-stage-hit") {
            let _ = click_run.try_set_value(ClickRun::Elsewhere);
        }
        if ui.active_menu.try_get_untracked().flatten().is_some()
            && !event_within(&ev, MENU_KEEP_OPEN_SELECTOR)
        {
            overlay_dismissed_down.with_value(|c| c.set(true));
            ui.close_menu_for(false, Some(controller));
        } else {
            overlay_dismissed_down.with_value(|c| c.set(false));
        }
    });
    on_cleanup(move || outside_handle.remove());

    // Release pointer-down chrome pin whenever the pointer goes up anywhere.
    let pointer_up_handle = window_event_listener(leptos::ev::pointerup, move |_| {
        if ui
            .pointer_down_in_chrome
            .try_get_untracked()
            .unwrap_or(false)
        {
            set_if_changed(ui.pointer_down_in_chrome, false);
            ui.bump_osd(controller);
        }
    });
    let pointer_cancel_handle = window_event_listener(leptos::ev::pointercancel, move |_| {
        if ui
            .pointer_down_in_chrome
            .try_get_untracked()
            .unwrap_or(false)
        {
            set_if_changed(ui.pointer_down_in_chrome, false);
            ui.bump_osd(controller);
        }
    });
    on_cleanup(move || {
        pointer_up_handle.remove();
        pointer_cancel_handle.remove();
    });

    on_cleanup(move || {
        let _ = mouse_click_timer.try_update_value(|slot| slot.take());
        let _ = touch_tap_timer.try_update_value(|slot| slot.take());
        ui.clear_timers();
    });

    let is_recent_touch = move || {
        let ms = last_touch_ms.with_value(Cell::get);
        ms > 0.0 && js_sys::Date::now() - ms < RECENT_TOUCH_GUARD_MS
    };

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
            if ui.focus_in_osd.try_get_untracked() == Some(true)
                && !active_element_is_focus_visible()
            {
                set_if_changed(ui.focus_in_osd, false);
            }
            ui.bump_osd(controller);
        }
    };

    let on_root_pointer_leave = move |ev: PointerEvent| {
        if ev.pointer_type() == "mouse"
            && matches!(
                controller.status.get_untracked(),
                PlayerStatus::Playing | PlayerStatus::Buffering
            )
        {
            ui.bump_osd(controller);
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
        let now = js_sys::Date::now();
        last_touch_ms.with_value(|c| c.set(now));

        if overlay_dismissed_down.with_value(|c| c.replace(false)) {
            last_touch_tap.with_value(|c| c.set(None));
            let _ = touch_tap_timer.try_update_value(|slot| slot.take());
            return;
        }

        if ui.has_modal_overlay_untracked() {
            ui.dismiss_modal_overlays_quietly();
            last_touch_tap.with_value(|c| c.set(None));
            let _ = touch_tap_timer.try_update_value(|slot| slot.take());
            return;
        }

        // The second tap of a double tap on Skip or Up Next, through controls that just appeared.
        if ui.tap_guard.try_get_untracked().unwrap_or(false) {
            last_touch_tap.with_value(|c| c.set(None));
            return;
        }

        let third = stage_third(ev.client_x());
        let prev = last_touch_tap.with_value(Cell::get);
        let is_live = controller.is_live.get_untracked();
        let can_seek = !is_live
            && controller
                .session
                .with_untracked(|s| s.as_ref().is_some_and(|x| x.can_seek));

        // Double-tap on left/right third seeks (or explains Live TV can't seek).
        if let Some((prev_ms, prev_third)) = prev {
            if now - prev_ms <= TOUCH_DOUBLE_TAP_MS
                && prev_third == third
                && third != StageThird::Center
            {
                let _ = touch_tap_seq.try_with_value(|c| c.set(c.get().wrapping_add(1)));
                let _ = touch_tap_timer.try_update_value(|slot| slot.take());
                last_touch_tap.with_value(|c| c.set(Some((now, third))));
                if can_seek {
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
                } else if is_live {
                    if controller.behind_live.get_untracked() {
                        ui.show_feedback(FeedbackSide::Center, "Can't seek — use Go live", false);
                        ui.announce("Live TV can't seek. Select Go live to jump to live.");
                    } else {
                        ui.show_feedback(FeedbackSide::Center, "Live TV can't seek", false);
                        ui.announce("Live TV can't seek");
                    }
                }
                return;
            }
        }

        // Centre third (and non-seekable streams): zero-latency immediate OSD toggle.
        if third == StageThird::Center || !can_seek {
            let _ = touch_tap_seq.try_with_value(|c| c.set(c.get().wrapping_add(1)));
            let _ = touch_tap_timer.try_update_value(|slot| slot.take());
            last_touch_tap.with_value(|c| {
                c.set((third != StageThird::Center && is_live).then_some((now, third)));
            });
            ui.toggle_osd(controller);
            return;
        }

        // Side thirds on seekable media: reveal immediately, defer only the hide so double-tap
        // seek doesn't flash the OSD off and back on.
        last_touch_tap.with_value(|c| c.set(Some((now, third))));
        if !ui.chrome_visible_untracked(controller) {
            let _ = touch_tap_seq.try_with_value(|c| c.set(c.get().wrapping_add(1)));
            let _ = touch_tap_timer.try_update_value(|slot| slot.take());
            ui.bump_osd(controller);
            return;
        }

        let seq = touch_tap_seq
            .try_with_value(|c| {
                let n = c.get().wrapping_add(1);
                c.set(n);
                n
            })
            .unwrap_or(0);
        let timer = Timeout::new(TOUCH_SINGLE_TAP_DELAY_MS, move || {
            if touch_tap_seq.try_with_value(Cell::get) == Some(seq) {
                let _ = last_touch_tap.try_with_value(|c| c.set(None));
                ui.hide_osd(controller);
            }
        });
        let _ = touch_tap_timer.try_set_value(Some(timer));
    };

    let on_stage_click = move |ev: web_sys::MouseEvent| {
        if ev.button() != 0 || is_recent_touch() {
            return;
        }
        let first = ev.detail() <= 1;
        if !first && click_run.get_value() == ClickRun::Elsewhere {
            return;
        }
        if overlay_dismissed_down.with_value(|c| c.replace(false)) {
            if first {
                click_run.set_value(ClickRun::ClosedOverlay);
            }
            set_if_changed(ui.focus_in_osd, false);
            ui.focus_stage();
            return;
        }
        if ui.has_modal_overlay_untracked() {
            if first {
                click_run.set_value(ClickRun::ClosedOverlay);
            }
            ui.dismiss_modal_overlays_quietly();
            set_if_changed(ui.focus_in_osd, false);
            ui.focus_stage();
            return;
        }
        if first {
            click_run.set_value(ClickRun::Stage);
            click_toggled_play.set_value(false);
        }
        // Moving focus onto the stage lets the OSD auto-hide cleanly once playback resumes.
        set_if_changed(ui.focus_in_osd, false);
        ui.focus_stage();

        let seq = mouse_click_seq
            .try_with_value(|c| {
                let n = c.get().wrapping_add(1);
                c.set(n);
                n
            })
            .unwrap_or(0);
        let timer = Timeout::new(MOUSE_CLICK_DELAY_MS, move || {
            if mouse_click_seq.try_with_value(Cell::get) != Some(seq) {
                return;
            }
            // The item can end or fail during the delay; its card owns the next action then.
            let card_owns_stage = matches!(
                controller.status.try_get_untracked(),
                None | Some(
                    PlayerStatus::Idle
                        | PlayerStatus::AwaitingStart
                        | PlayerStatus::Ended
                        | PlayerStatus::Error
                )
            );
            if !card_owns_stage {
                controller.toggle_play();
                let _ = click_toggled_play.try_set_value(true);
                ui.bump_osd(controller);
            }
        });
        let _ = mouse_click_timer.try_set_value(Some(timer));
    };

    let on_stage_dblclick = move |_| {
        if is_recent_touch() || click_run.get_value() != ClickRun::Stage {
            return;
        }
        let _ = mouse_click_seq.try_with_value(|c| c.set(c.get().wrapping_add(1)));
        let _ = mouse_click_timer.try_update_value(|slot| slot.take());
        // A slow double click lets the first click's play/pause through before it ends; undo that.
        if click_toggled_play.get_value() {
            click_toggled_play.set_value(false);
            controller.toggle_play();
        }
        // Further clicks in this sequence (a triple click) don't toggle anything.
        click_run.set_value(ClickRun::Elsewhere);
        controller.toggle_fullscreen();
        ui.bump_osd(controller);
    };

    let stage_takes_over = Memo::new(move |_| {
        matches!(
            controller.status.get(),
            PlayerStatus::AwaitingStart | PlayerStatus::Ended | PlayerStatus::Error
        )
    });

    let chrome_visible = Memo::new(move |_| ui.chrome_visible(controller));
    let top_visible = Memo::new(move |_| !stage_takes_over.get() && chrome_visible.get());
    let bottom_visible = Memo::new(move |_| {
        !stage_takes_over.get()
            && matches!(
                controller.status.get(),
                PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
            )
            && chrome_visible.get()
    });
    let idle_cursor = Memo::new(move |_| {
        !stage_takes_over.get()
            && matches!(
                controller.status.get(),
                PlayerStatus::Playing | PlayerStatus::Buffering
            )
            && !chrome_visible.get()
    });

    view! {
        <div
            class="mh-player"
            class:mh-player--idle=move || idle_cursor.get()
            node_ref=root_ref
            tabindex="-1"
            data-panel-open=move || bool_attr(ui.active_panel.get().is_some())
            data-panel=move || ui.active_panel.get().map(PlayerPanel::attr)
            data-menu-open=move || bool_attr(ui.active_menu.get().is_some())
            data-stats-open=move || bool_attr(ui.stats_open.get() && !stage_takes_over.get())
            data-card-open=move || bool_attr(stage_takes_over.get())
            data-tap-guard=move || bool_attr(ui.tap_guard.get())
            data-fullscreen=move || bool_attr(controller.fullscreen.get())
            data-seek-preview=move || bool_attr(ui.seek_preview_active.get())
            on:pointermove=on_root_pointer_move
            on:pointerleave=on_root_pointer_leave
        >
            <video
                class="mh-player-video"
                node_ref=video_ref
                playsinline=true
                prop:loop=move || {
                    ui.repeat_one.get()
                        && !controller.is_live.get()
                        && controller.sleep_timer_mode.get() != SleepTimerMode::EndOfEpisode
                }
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

            <SubtitleOverlay controller=controller ui=ui chrome_visible=chrome_visible />
            <TopBar controller=controller ui=ui visible=top_visible />
            <StatsPanel controller=controller ui=ui osd_visible=top_visible />
            <CenterStageHud controller=controller ui=ui visible=top_visible />
            <CornerActionStack controller=controller ui=ui osd_visible=bottom_visible />
            <BottomBar controller=controller ui=ui visible=bottom_visible />

            <ResumeOverlay controller=controller />
            <EndCardOverlay controller=controller />
            <ErrorOverlay controller=controller ui=ui />

            <PlayerMenuHost controller=controller ui=ui />
            <PlayerPanelHost controller=controller ui=ui />
            <crate::player::syncplay::SyncPlayBar controller=controller />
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
