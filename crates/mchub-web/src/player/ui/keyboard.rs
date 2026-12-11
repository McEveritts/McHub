//! Window-scoped keyboard shortcut handler implementing `docs/NATIVE_PLAYER.md` §8.

use leptos::prelude::*;
use mchub_models::{SubtitleRenderer, PLAYER_PLAYBACK_RATES};
use wasm_bindgen::JsCast;
use web_sys::{Element, KeyboardEvent};

use crate::player::{PlayerController, PlayerStatus};

use super::format::{format_rate_chip, format_rate_label, format_time};
use super::state::{is_editable_target, FeedbackSide, UiState};

fn target_is_interactive_button(ev: &KeyboardEvent) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<Element>().ok())
        .is_some_and(|el| {
            let tag = el.tag_name().to_ascii_uppercase();
            matches!(tag.as_str(), "BUTTON" | "A" | "SUMMARY")
        })
}

fn target_is_slider(ev: &KeyboardEvent) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<Element>().ok())
        .is_some_and(|el| {
            if el.get_attribute("role").as_deref() == Some("slider") {
                return true;
            }
            el.tag_name().eq_ignore_ascii_case("input")
                && el
                    .get_attribute("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("range"))
        })
}

fn cycle_subtitles(controller: PlayerController, ui: UiState) {
    let tracks = controller.session.with_untracked(|s| {
        s.as_ref()
            .map(|s| {
                s.subtitle_tracks
                    .iter()
                    .filter(|t| t.renderer != SubtitleRenderer::Unsupported)
                    .map(|t| (t.index, t.display_title.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    if tracks.is_empty() {
        ui.show_feedback(FeedbackSide::Center, "No subtitles", false);
        ui.announce("No subtitles available");
        return;
    }
    let current = controller.selected_subtitle.get_untracked();
    let next = match current {
        None => tracks.first().cloned(),
        Some(idx) => {
            let pos = tracks.iter().position(|(i, _)| *i == idx);
            pos.and_then(|i| tracks.get(i + 1).cloned())
        }
    };
    match next {
        Some((idx, title)) => {
            controller.select_subtitle(Some(idx));
            ui.show_feedback(FeedbackSide::Center, format!("Subtitles: {title}"), false);
            ui.announce(format!("Subtitles set to {title}"));
        }
        None => {
            controller.select_subtitle(None);
            ui.show_feedback(FeedbackSide::Center, "Subtitles off", false);
            ui.announce("Subtitles off");
        }
    }
}

fn cycle_audio(controller: PlayerController, ui: UiState) {
    let tracks = controller.session.with_untracked(|s| {
        s.as_ref()
            .map(|s| {
                s.audio_tracks
                    .iter()
                    .map(|t| (t.index, t.display_title.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });
    if tracks.len() < 2 {
        return;
    }
    let current = controller.selected_audio.get_untracked();
    let next_idx = current
        .and_then(|idx| tracks.iter().position(|(i, _)| *i == idx))
        .map_or(0, |i| (i + 1) % tracks.len());
    let (track_index, title) = &tracks[next_idx];
    controller.select_audio(*track_index);
    ui.show_feedback(FeedbackSide::Center, format!("Audio: {title}"), false);
    ui.announce(format!("Audio set to {title}"));
}

fn step_playback_rate(controller: PlayerController, ui: UiState, faster: bool) {
    if controller.is_live.get_untracked() {
        return;
    }
    let current = controller.playback_rate.get_untracked();
    let target = if faster {
        PLAYER_PLAYBACK_RATES
            .iter()
            .copied()
            .map(f64::from)
            .find(|r| *r > current + 0.01)
    } else {
        PLAYER_PLAYBACK_RATES
            .iter()
            .rev()
            .copied()
            .map(f64::from)
            .find(|r| *r < current - 0.01)
    };
    if let Some(rate) = target {
        controller.set_playback_rate(rate);
        ui.show_feedback(FeedbackSide::Center, format_rate_chip(rate), false);
        ui.announce(format!("Playback speed {}", format_rate_label(rate)));
    }
}

/// Attach the player's global keyboard shortcuts and remove them automatically on cleanup.
pub fn install_keyboard_shortcuts(controller: PlayerController, ui: UiState) {
    let owner = Owner::current();
    let handle = window_event_listener(leptos::ev::keydown, move |ev: KeyboardEvent| {
        let run = || handle_keydown(controller, ui, &ev);
        if let Some(ref o) = owner {
            o.with(run);
        } else {
            run();
        }
    });

    on_cleanup(move || handle.remove());
}

fn handle_keydown(controller: PlayerController, ui: UiState, ev: &KeyboardEvent) {
    if ev.ctrl_key() || ev.meta_key() || ev.alt_key() {
        return;
    }
    let key = ev.key();

    if is_editable_target(ev) {
        if key == "Escape" && ui.active_panel.get_untracked().is_some() {
            ev.prevent_default();
            ui.close_overlays();
        }
        return;
    }

    if key == "Escape" {
        if ui.shortcuts_open.get_untracked()
            || ui.active_menu.get_untracked().is_some()
            || ui.active_panel.get_untracked().is_some()
        {
            ev.prevent_default();
            ui.close_overlays();
            ui.bump_osd(controller);
        } else if ui.stats_open.get_untracked() {
            ev.prevent_default();
            ui.stats_open.set(false);
            ui.announce("Playback info closed");
        } else if controller.fullscreen.get_untracked() {
            ev.prevent_default();
            controller.toggle_fullscreen();
            ui.announce("Exited fullscreen");
        }
        return;
    }

    if key == "?" {
        ev.prevent_default();
        if ui.shortcuts_open.get_untracked() {
            ui.close_overlays();
        } else {
            ui.open_shortcuts(None, controller);
        }
        return;
    }

    // Leave all other keys to focused menus, sheets, and dialogs so keyboard traversal works.
    if ui.shortcuts_open.get_untracked()
        || ui.active_menu.get_untracked().is_some()
        || ui.active_panel.get_untracked().is_some()
    {
        return;
    }

    let status = controller.status.get_untracked();
    if matches!(status, PlayerStatus::Error | PlayerStatus::LoadingItem) {
        return;
    }

    let on_slider = target_is_slider(ev);
    let can_seek = !controller.is_live.get_untracked()
        && controller
            .session
            .with_untracked(|s| s.as_ref().is_some_and(|s| s.can_seek));

    match key.as_str() {
        " " => {
            if target_is_interactive_button(ev) {
                return;
            }
            ev.prevent_default();
            let will_pause = matches!(status, PlayerStatus::Playing | PlayerStatus::Buffering);
            controller.toggle_play();
            ui.show_feedback(
                FeedbackSide::Center,
                if will_pause { "Paused" } else { "Playing" },
                false,
            );
            ui.bump_osd(controller);
        }
        "k" | "K" => {
            ev.prevent_default();
            let will_pause = matches!(status, PlayerStatus::Playing | PlayerStatus::Buffering);
            controller.toggle_play();
            ui.show_feedback(
                FeedbackSide::Center,
                if will_pause { "Paused" } else { "Playing" },
                false,
            );
            ui.bump_osd(controller);
        }
        "j" | "J" => {
            if can_seek {
                ev.prevent_default();
                let secs = i64::from(controller.prefs.get_untracked().skip_back_secs);
                controller.seek_by(-(secs as f64));
                ui.show_seek_delta(-secs, false);
                ui.bump_osd(controller);
            }
        }
        "ArrowLeft" if !on_slider => {
            if can_seek {
                ev.prevent_default();
                let secs = i64::from(controller.prefs.get_untracked().skip_back_secs);
                controller.seek_by(-(secs as f64));
                ui.show_seek_delta(-secs, false);
                ui.bump_osd(controller);
            }
        }
        "l" | "L" => {
            if can_seek {
                ev.prevent_default();
                let secs = i64::from(controller.prefs.get_untracked().skip_forward_secs);
                controller.seek_by(secs as f64);
                ui.show_seek_delta(secs, false);
                ui.bump_osd(controller);
            }
        }
        "ArrowRight" if !on_slider => {
            if can_seek {
                ev.prevent_default();
                let secs = i64::from(controller.prefs.get_untracked().skip_forward_secs);
                controller.seek_by(secs as f64);
                ui.show_seek_delta(secs, false);
                ui.bump_osd(controller);
            }
        }
        "ArrowUp" if !on_slider => {
            ev.prevent_default();
            let next = (controller.volume.get_untracked() + 0.05).clamp(0.0, 1.0);
            controller.set_volume(next);
            let pct = (next * 100.0).round() as u32;
            let msg = format!("Volume {pct}%");
            ui.show_feedback(FeedbackSide::Center, msg.clone(), false);
            ui.announce(msg);
            ui.bump_osd(controller);
        }
        "ArrowDown" if !on_slider => {
            ev.prevent_default();
            let next = (controller.volume.get_untracked() - 0.05).clamp(0.0, 1.0);
            controller.set_volume(next);
            let pct = (next * 100.0).round() as u32;
            let msg = format!("Volume {pct}%");
            ui.show_feedback(FeedbackSide::Center, msg.clone(), false);
            ui.announce(msg);
            ui.bump_osd(controller);
        }
        "m" | "M" => {
            ev.prevent_default();
            controller.toggle_mute();
            let muted = controller.muted.get_untracked();
            let msg = if muted {
                "Muted".to_string()
            } else {
                let pct = (controller.volume.get_untracked() * 100.0).round() as u32;
                format!("Volume {pct}%")
            };
            ui.show_feedback(FeedbackSide::Center, msg.clone(), false);
            ui.announce(msg);
            ui.bump_osd(controller);
        }
        "f" | "F" => {
            ev.prevent_default();
            controller.toggle_fullscreen();
            let fs = controller.fullscreen.get_untracked();
            ui.announce(if fs {
                "Entered fullscreen"
            } else {
                "Exited fullscreen"
            });
            ui.bump_osd(controller);
        }
        "c" | "C" => {
            ev.prevent_default();
            cycle_subtitles(controller, ui);
            ui.bump_osd(controller);
        }
        "a" | "A" => {
            ev.prevent_default();
            cycle_audio(controller, ui);
            ui.bump_osd(controller);
        }
        "p" if !ev.shift_key() => {
            if controller.pip_supported.get_untracked() {
                ev.prevent_default();
                controller.toggle_pip();
                let active = controller.pip.get_untracked();
                ui.announce(if active {
                    "Entered Picture in Picture"
                } else {
                    "Exited Picture in Picture"
                });
                ui.bump_osd(controller);
            }
        }
        "p" | "P" if ev.shift_key() => {
            ev.prevent_default();
            controller.play_previous();
            ui.bump_osd(controller);
        }
        "n" | "N" => {
            let has_next = controller
                .item
                .with_untracked(|i| i.as_ref().is_some_and(|x| x.next.is_some()));
            if has_next {
                ev.prevent_default();
                controller.play_next();
                ui.bump_osd(controller);
            }
        }
        "s" | "S" => {
            if let Some(seg) = controller.active_segment.get_untracked() {
                ev.prevent_default();
                let label = super::format::segment_kind_label(seg.kind);
                controller.skip_segment();
                ui.show_feedback(FeedbackSide::Right, format!("Skipped {label}"), false);
                ui.announce(format!("Skipped {label}"));
                ui.bump_osd(controller);
            }
        }
        "Home" if !on_slider => {
            if can_seek {
                ev.prevent_default();
                controller.seek_to(0.0);
                ui.show_feedback(FeedbackSide::Left, "0:00", false);
                ui.bump_osd(controller);
            }
        }
        "End" if !on_slider => {
            if can_seek {
                if let Some(dur) = controller.duration_secs.get_untracked() {
                    ev.prevent_default();
                    controller.seek_to(dur);
                    ui.show_feedback(FeedbackSide::Right, format_time(dur), false);
                    ui.bump_osd(controller);
                }
            }
        }
        "," if !ev.shift_key() => {
            if status == PlayerStatus::Paused && can_seek {
                ev.prevent_default();
                controller.frame_step(false);
                ui.show_feedback(FeedbackSide::Left, "−1 frame", false);
                ui.bump_osd(controller);
            }
        }
        "." if !ev.shift_key() => {
            if status == PlayerStatus::Paused && can_seek {
                ev.prevent_default();
                controller.frame_step(true);
                ui.show_feedback(FeedbackSide::Right, "+1 frame", false);
                ui.bump_osd(controller);
            }
        }
        "<" => {
            ev.prevent_default();
            step_playback_rate(controller, ui, false);
            ui.bump_osd(controller);
        }
        ">" => {
            ev.prevent_default();
            step_playback_rate(controller, ui, true);
            ui.bump_osd(controller);
        }
        "i" | "I" => {
            ev.prevent_default();
            let next = !ui.stats_open.get_untracked();
            ui.stats_open.set(next);
            ui.announce(if next {
                "Playback info shown"
            } else {
                "Playback info hidden"
            });
        }
        digit if digit.len() == 1 && !ev.shift_key() => {
            if let Some(d) = digit.chars().next().and_then(|c| c.to_digit(10)) {
                if can_seek {
                    if let Some(dur) = controller
                        .duration_secs
                        .get_untracked()
                        .filter(|v| v.is_finite() && *v > 0.0)
                    {
                        ev.prevent_default();
                        let target = dur * (f64::from(d) * 0.1);
                        controller.seek_to(target);
                        ui.show_feedback(FeedbackSide::Center, format_time(target), false);
                        ui.bump_osd(controller);
                    }
                }
            }
        }
        _ => {}
    }
}
