//! Window-scoped keyboard shortcut handler implementing `docs/NATIVE_PLAYER.md` §8.

use leptos::prelude::*;
use mchub_models::{ticks_to_secs, PlayerChapter, SubtitleRenderer, PLAYER_PLAYBACK_RATES};
use wasm_bindgen::JsCast;
use web_sys::{Element, KeyboardEvent};

use crate::player::{clamp_subtitle_offset, PlayerController, PlayerStatus};

use super::format::{
    format_offset, format_rate_chip, format_rate_label, format_time, shifted_skip_secs,
};
use super::state::{is_editable_target, FeedbackSide, UiState};

fn target_is_interactive_button(ev: &KeyboardEvent) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<Element>().ok())
        .is_some_and(|el| {
            let tag = el.tag_name().to_ascii_uppercase();
            matches!(tag.as_str(), "BUTTON" | "A" | "SUMMARY")
                || el.get_attribute("role").as_deref() == Some("button")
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
    if tracks.is_empty() {
        ui.show_feedback(FeedbackSide::Center, "No audio tracks", false);
        ui.announce("No audio tracks available");
        return;
    }
    if tracks.len() == 1 {
        ui.show_feedback(FeedbackSide::Center, "Only one audio track", false);
        ui.announce("Only one audio track");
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

/// Find the target timestamp and label for previous/next chapter navigation.
pub(crate) fn find_chapter_jump(
    chapters: &[PlayerChapter],
    pos_secs: f64,
    next: bool,
) -> Option<(f64, String)> {
    if chapters.is_empty() {
        return None;
    }
    let pos = if pos_secs.is_finite() && pos_secs > 0.0 {
        pos_secs
    } else {
        0.0
    };
    let mut current_idx: Option<usize> = None;
    for (idx, ch) in chapters.iter().enumerate() {
        if ticks_to_secs(ch.start_ticks) <= pos + 0.25 {
            current_idx = Some(idx);
        } else {
            break;
        }
    }
    let target_idx = if next {
        match current_idx {
            Some(i) if i + 1 < chapters.len() => i + 1,
            None => 0,
            _ => return None,
        }
    } else {
        match current_idx {
            Some(i) => {
                let start = ticks_to_secs(chapters[i].start_ticks);
                if pos - start > 3.0 || i == 0 {
                    i
                } else {
                    i - 1
                }
            }
            None => 0,
        }
    };
    let ch = &chapters[target_idx];
    let start = ticks_to_secs(ch.start_ticks).max(0.0);
    let label = if ch.name.trim().is_empty() {
        format!("Chapter {}", target_idx + 1)
    } else {
        ch.name.trim().to_string()
    };
    Some((start, label))
}

fn clamped_seek_target(controller: PlayerController, delta_secs: f64) -> f64 {
    let pos = controller.position_secs.try_get_untracked().unwrap_or(0.0);
    let raw = (pos + delta_secs).max(0.0);
    match controller
        .duration_secs
        .try_get_untracked()
        .flatten()
        .filter(|d| d.is_finite() && *d > 0.0)
    {
        Some(dur) => raw.min(dur),
        None => raw,
    }
}

/// Whether the key event comes from a control in the top bar, centre row, dock, or the corner
/// stack (skip and Up Next), all of which pin the OSD while focused.
fn target_in_osd(ev: &KeyboardEvent) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<Element>().ok())
        .and_then(|el| {
            el.closest(
                ".mh-player-top, .mh-player-center-row, .mh-player-bottom, .mh-player-corner-stack",
            )
            .ok()
            .flatten()
        })
        .is_some()
}

/// The id of the focused element, if it has one.
fn focused_element_id() -> Option<String> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .map(|el| el.id())
        .filter(|id| !id.is_empty())
}

fn nudge_subtitle_offset(controller: PlayerController, ui: UiState, delta_secs: f64) {
    let primary = controller.selected_subtitle.get_untracked();
    let secondary = controller.secondary_subtitle.get_untracked();
    if primary.is_none() && secondary.is_none() {
        ui.show_feedback(FeedbackSide::Center, "No subtitles active", false);
        ui.announce("No subtitles active");
        return;
    }
    let burn_in_only = secondary.is_none()
        && primary.is_some_and(|idx| {
            controller.session.with_untracked(|s| {
                s.as_ref().is_some_and(|x| {
                    x.subtitle_tracks
                        .iter()
                        .find(|t| t.index == idx)
                        .is_some_and(|t| t.renderer == SubtitleRenderer::BurnIn)
                })
            })
        });
    if burn_in_only {
        ui.show_feedback(
            FeedbackSide::Center,
            "Burned-in subtitles can't be shifted",
            false,
        );
        ui.announce("Burned-in subtitles can't be shifted");
        return;
    }
    let next = clamp_subtitle_offset(controller.subtitle_offset_secs.get_untracked() + delta_secs);
    controller.set_subtitle_offset(next);
    let label = format_offset(next);
    ui.show_feedback(
        FeedbackSide::Center,
        format!("Subtitle offset: {label}"),
        false,
    );
    ui.announce(format!("Subtitle offset {label}"));
}

fn live_seek_denied(controller: PlayerController, ui: UiState, ev: &KeyboardEvent) {
    if controller.is_live.get_untracked() {
        ev.prevent_default();
        if controller.behind_live.get_untracked() {
            ui.show_feedback(FeedbackSide::Center, "Can't seek — use Go live", false);
            ui.announce("Live TV can't seek. Select Go live to jump to live.");
        } else {
            ui.show_feedback(FeedbackSide::Center, "Live TV can't seek", false);
            ui.announce("Live TV can't seek");
        }
        ui.bump_osd(controller);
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
    if ev.is_composing() {
        return;
    }

    let key = ev.key();

    // Reveal a hidden OSD immediately on Tab before any early returns so keyboard focus
    // lands directly on the controls.
    if key == "Tab" {
        ui.bump_osd(controller);
    }

    if ev.ctrl_key() || ev.meta_key() || ev.alt_key() {
        return;
    }

    if is_editable_target(ev) {
        if key == "Escape" && ui.active_panel.get_untracked().is_some() {
            ev.prevent_default();
            ui.close_panel_for(true, Some(controller));
        }
        return;
    }

    // Esc cascade (docs §8): shortcuts -> submenu step-back -> root menu -> panel -> stats -> fullscreen.
    if key == "Escape" {
        if ev.repeat() {
            return;
        }
        if ui.shortcuts_open.get_untracked() {
            ev.prevent_default();
            ui.close_shortcuts_for(true, Some(controller));
            ui.bump_osd(controller);
        } else if ui.active_menu.get_untracked().is_some() {
            ev.prevent_default();
            if !ui.menu_step_back() {
                ui.close_menu_for(true, Some(controller));
            }
            ui.bump_osd(controller);
        } else if ui.active_panel.get_untracked().is_some() {
            ev.prevent_default();
            ui.close_panel_for(true, Some(controller));
            ui.bump_osd(controller);
        } else if ui.stats_open.get_untracked() {
            ev.prevent_default();
            ui.stats_open.set(false);
            ui.announce("Playback info closed");
        } else if target_in_osd(ev) {
            // Hand focus back to the video so the controls can auto-hide again.
            ev.prevent_default();
            ui.focus_in_osd.set(false);
            ui.focus_stage();
            ui.bump_osd(controller);
        } else if controller.fullscreen.get_untracked() {
            ev.prevent_default();
            controller.toggle_fullscreen();
        }
        return;
    }

    if key == "?" {
        if ev.repeat() {
            return;
        }
        ev.prevent_default();
        if ui.shortcuts_open.get_untracked() {
            ui.close_shortcuts_for(true, Some(controller));
        } else {
            // Closing with the keyboard returns focus to whatever had it.
            let trigger = focused_element_id();
            ui.open_shortcuts(trigger.as_deref(), controller);
        }
        return;
    }

    // Leave keys to modal dialogs, anchored menus, and compact modal sheets.
    // Docked non-modal panels (wide panels and Chat) keep player shortcuts active.
    if ui.has_modal_overlay_untracked() {
        return;
    }

    let status = controller.status.get_untracked();
    if !matches!(
        status,
        PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
    ) {
        return;
    }

    // Ignore auto-repeat for every non-seek action; held arrow keys may repeat seeks & volume.
    if ev.repeat()
        && !matches!(
            key.as_str(),
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown"
        )
    {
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
                let target = clamped_seek_target(controller, -(secs as f64));
                controller.seek_to(target);
                ui.show_seek_delta(-secs, false);
                ui.show_seek_preview(target);
                ui.bump_osd(controller);
            } else {
                live_seek_denied(controller, ui, ev);
            }
        }
        "ArrowLeft" if !on_slider => {
            if can_seek {
                ev.prevent_default();
                let base = controller.prefs.get_untracked().skip_back_secs;
                let secs = i64::from(if ev.shift_key() {
                    shifted_skip_secs(base)
                } else {
                    base
                });
                let target = clamped_seek_target(controller, -(secs as f64));
                controller.seek_to(target);
                ui.show_seek_delta(-secs, false);
                ui.show_seek_preview(target);
                ui.bump_osd(controller);
            } else {
                live_seek_denied(controller, ui, ev);
            }
        }
        "l" | "L" => {
            if can_seek {
                ev.prevent_default();
                let secs = i64::from(controller.prefs.get_untracked().skip_forward_secs);
                let target = clamped_seek_target(controller, secs as f64);
                controller.seek_to(target);
                ui.show_seek_delta(secs, false);
                ui.show_seek_preview(target);
                ui.bump_osd(controller);
            } else {
                live_seek_denied(controller, ui, ev);
            }
        }
        "ArrowRight" if !on_slider => {
            if can_seek {
                ev.prevent_default();
                let base = controller.prefs.get_untracked().skip_forward_secs;
                let secs = i64::from(if ev.shift_key() {
                    shifted_skip_secs(base)
                } else {
                    base
                });
                let target = clamped_seek_target(controller, secs as f64);
                controller.seek_to(target);
                ui.show_seek_delta(secs, false);
                ui.show_seek_preview(target);
                ui.bump_osd(controller);
            } else {
                live_seek_denied(controller, ui, ev);
            }
        }
        "PageDown" if !on_slider => {
            if can_seek {
                let jump = controller.item.with_untracked(|item| {
                    let chapters = &item.as_ref()?.chapters;
                    find_chapter_jump(chapters, controller.position_secs.get_untracked(), false)
                });
                if let Some((target, label)) = jump {
                    ev.prevent_default();
                    controller.seek_to(target);
                    ui.show_feedback(FeedbackSide::Left, label.clone(), false);
                    ui.show_seek_preview(target);
                    ui.announce(format!("Chapter: {label}"));
                    ui.bump_osd(controller);
                }
            } else {
                live_seek_denied(controller, ui, ev);
            }
        }
        "PageUp" if !on_slider => {
            if can_seek {
                let jump = controller.item.with_untracked(|item| {
                    let chapters = &item.as_ref()?.chapters;
                    find_chapter_jump(chapters, controller.position_secs.get_untracked(), true)
                });
                if let Some((target, label)) = jump {
                    ev.prevent_default();
                    controller.seek_to(target);
                    ui.show_feedback(FeedbackSide::Right, label.clone(), false);
                    ui.show_seek_preview(target);
                    ui.announce(format!("Chapter: {label}"));
                    ui.bump_osd(controller);
                }
            } else {
                live_seek_denied(controller, ui, ev);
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
        "p" | "P" if !ev.shift_key() => {
            if controller.pip_supported.get_untracked() {
                ev.prevent_default();
                controller.toggle_pip();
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
                ui.show_seek_preview(0.0);
                ui.bump_osd(controller);
            } else {
                live_seek_denied(controller, ui, ev);
            }
        }
        "End" if !on_slider => {
            if can_seek {
                if let Some(dur) = controller.duration_secs.get_untracked() {
                    ev.prevent_default();
                    controller.seek_to(dur);
                    ui.show_feedback(FeedbackSide::Right, format_time(dur), false);
                    ui.show_seek_preview(dur);
                    ui.bump_osd(controller);
                }
            } else if controller.is_live.get_untracked() && controller.behind_live.get_untracked() {
                ev.prevent_default();
                controller.go_live();
                ui.show_feedback(FeedbackSide::Center, "Live", false);
                ui.announce("Jumped to live");
                ui.bump_osd(controller);
            } else {
                live_seek_denied(controller, ui, ev);
            }
        }
        "g" | "G" => {
            ev.prevent_default();
            nudge_subtitle_offset(controller, ui, -0.1);
            ui.bump_osd(controller);
        }
        "h" | "H" => {
            ev.prevent_default();
            nudge_subtitle_offset(controller, ui, 0.1);
            ui.bump_osd(controller);
        }
        "," if !ev.shift_key() => {
            if status == PlayerStatus::Paused && can_seek {
                ev.prevent_default();
                controller.frame_step(false);
                ui.show_feedback(FeedbackSide::Left, "−1 frame", false);
                ui.bump_osd(controller);
            } else if !can_seek {
                live_seek_denied(controller, ui, ev);
            }
        }
        "." if !ev.shift_key() => {
            if status == PlayerStatus::Paused && can_seek {
                ev.prevent_default();
                controller.frame_step(true);
                ui.show_feedback(FeedbackSide::Right, "+1 frame", false);
                ui.bump_osd(controller);
            } else if !can_seek {
                live_seek_denied(controller, ui, ev);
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
                        ui.show_seek_preview(target);
                        ui.bump_osd(controller);
                    }
                } else {
                    live_seek_denied(controller, ui, ev);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::secs_to_ticks;

    #[test]
    fn jumps_to_previous_and_next_chapters() {
        let chapters = vec![
            PlayerChapter {
                name: "Cold Open".into(),
                start_ticks: secs_to_ticks(0.0),
                image_url: None,
            },
            PlayerChapter {
                name: "Act One".into(),
                start_ticks: secs_to_ticks(120.0),
                image_url: None,
            },
            PlayerChapter {
                name: "Finale".into(),
                start_ticks: secs_to_ticks(600.0),
                image_url: None,
            },
        ];

        // Next chapter from Act One -> Finale
        assert_eq!(
            find_chapter_jump(&chapters, 150.0, true),
            Some((600.0, "Finale".into()))
        );
        // Next chapter from Finale -> None
        assert_eq!(find_chapter_jump(&chapters, 650.0, true), None);

        // Previous chapter > 3s into Act One -> start of Act One
        assert_eq!(
            find_chapter_jump(&chapters, 130.0, false),
            Some((120.0, "Act One".into()))
        );
        // Previous chapter <= 3s into Act One -> Cold Open
        assert_eq!(
            find_chapter_jump(&chapters, 121.5, false),
            Some((0.0, "Cold Open".into()))
        );
    }
}
