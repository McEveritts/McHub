//! Accessible seek bar with buffered ranges, chapter ticks, dedicated segment lane,
//! and hover/keyboard trickplay preview.

use leptos::prelude::*;
use mchub_models::{secs_to_ticks, ticks_to_secs};
use web_sys::{KeyboardEvent, PointerEvent};

use crate::player::PlayerController;

use super::format::{
    chapter_at, clamp_tooltip_px, format_time, format_time_spoken, segment_kind_attr,
    segment_kind_label, shifted_skip_secs, trickplay_tile,
};
use super::state::UiState;

const TRICKPLAY_MAX_WIDTH: u32 = 220;

#[component]
pub fn SeekBar(controller: PlayerController, ui: UiState) -> impl IntoView {
    let slider_ref = NodeRef::<leptos::html::Div>::new();
    let hover_state = RwSignal::new(Option::<(f64, f64, f64)>::None); // (secs, ratio, track_width)

    let can_seek = Memo::new(move |_| {
        controller
            .session
            .with(|s| s.as_ref().is_some_and(|s| s.can_seek))
            && controller
                .duration_secs
                .get()
                .is_some_and(|d| d.is_finite() && d > 0.0)
    });

    let duration = move || {
        controller
            .duration_secs
            .get()
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(0.0)
    };

    let display_pos = move || {
        let dur = duration();
        let raw = ui
            .scrub_secs
            .get()
            .unwrap_or_else(|| controller.position_secs.get());
        if dur > 0.0 {
            raw.clamp(0.0, dur)
        } else {
            0.0
        }
    };

    let played_pct = move || {
        let dur = duration();
        if dur > 0.0 {
            (display_pos() / dur * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    };

    let compute_from_client_x = move |client_x: i32| -> Option<(f64, f64, f64)> {
        let dur = controller
            .duration_secs
            .get_untracked()
            .filter(|d| d.is_finite() && *d > 0.0)?;
        let el = slider_ref.get_untracked()?;
        let rect = el.get_bounding_client_rect();
        if rect.width() <= 0.0 {
            return None;
        }
        let ratio = ((f64::from(client_x) - rect.left()) / rect.width()).clamp(0.0, 1.0);
        Some((ratio * dur, ratio, rect.width()))
    };

    let on_pointer_down = move |ev: PointerEvent| {
        if ev.button() != 0 && ev.pointer_type() == "mouse" {
            return;
        }
        if !can_seek.get_untracked() {
            return;
        }
        ev.prevent_default();
        ui.clear_seek_preview();
        if let Some(el) = slider_ref.get_untracked() {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
        if let Some((secs, ratio, width)) = compute_from_client_x(ev.client_x()) {
            ui.scrubbing.set(true);
            ui.scrub_secs.set(Some(secs));
            hover_state.set(Some((secs, ratio, width)));
            ui.bump_osd(controller);
        }
    };

    let on_pointer_move = move |ev: PointerEvent| {
        if !can_seek.get_untracked() {
            return;
        }
        let Some((secs, ratio, width)) = compute_from_client_x(ev.client_x()) else {
            return;
        };
        ui.clear_seek_preview();
        hover_state.set(Some((secs, ratio, width)));
        if ui.scrubbing.get_untracked() {
            ui.scrub_secs.set(Some(secs));
            ui.bump_osd(controller);
        }
    };

    let finish_scrub = move |ev: PointerEvent, commit: bool| {
        if !ui.scrubbing.get_untracked() {
            return;
        }
        if let Some(el) = slider_ref.get_untracked() {
            let _ = el.release_pointer_capture(ev.pointer_id());
        }
        let target = compute_from_client_x(ev.client_x())
            .map(|(secs, _, _)| secs)
            .or_else(|| ui.scrub_secs.get_untracked());
        ui.scrubbing.set(false);
        ui.scrub_secs.set(None);
        ui.focus_in_osd.set(false);
        ui.pointer_down_in_chrome.set(false);
        if ev.pointer_type() == "touch" {
            hover_state.set(None);
        }
        if commit {
            if let Some(secs) = target {
                controller.seek_to(secs);
            }
        }
        ui.focus_stage();
        ui.bump_osd(controller);
    };

    let on_pointer_up = move |ev: PointerEvent| finish_scrub(ev, true);
    let on_pointer_cancel = move |ev: PointerEvent| finish_scrub(ev, false);

    let on_pointer_leave = move |_| {
        if !ui.scrubbing.get_untracked() {
            hover_state.set(None);
        }
    };

    let on_key_down = move |ev: KeyboardEvent| {
        if ev.is_composing() || !can_seek.get_untracked() {
            return;
        }
        let dur = duration();
        let pos = controller.position_secs.get_untracked();
        let prefs = controller.prefs.get_untracked();
        let step_back = f64::from(if ev.shift_key() {
            shifted_skip_secs(prefs.skip_back_secs)
        } else {
            prefs.skip_back_secs
        });
        let step_fwd = f64::from(if ev.shift_key() {
            shifted_skip_secs(prefs.skip_forward_secs)
        } else {
            prefs.skip_forward_secs
        });
        let next = match ev.key().as_str() {
            "ArrowLeft" | "ArrowDown" => Some((pos - step_back).clamp(0.0, dur)),
            "ArrowRight" | "ArrowUp" => Some((pos + step_fwd).clamp(0.0, dur)),
            "PageDown" if !ev.repeat() => Some((pos - 60.0).clamp(0.0, dur)),
            "PageUp" if !ev.repeat() => Some((pos + 60.0).clamp(0.0, dur)),
            "Home" if !ev.repeat() => Some(0.0),
            "End" if !ev.repeat() => Some(dur),
            _ => None,
        };
        if let Some(target) = next {
            ev.prevent_default();
            ev.stop_propagation();
            controller.seek_to(target);
            ui.show_seek_preview(target);
            ui.bump_osd(controller);
        }
    };

    let on_focus_out = move |_| {
        ui.clear_seek_preview();
    };

    let active_preview = move || -> Option<(f64, f64, f64)> {
        if let Some(hover) = hover_state.get() {
            return Some(hover);
        }
        let kbd_secs = ui.kbd_seek_preview.get()?;
        let dur = duration();
        if dur <= 0.0 {
            return None;
        }
        let clamped = kbd_secs.clamp(0.0, dur);
        let ratio = (clamped / dur).clamp(0.0, 1.0);
        let track_width = slider_ref
            .get_untracked()
            .map(|el| el.get_bounding_client_rect().width())
            .filter(|w| w.is_finite() && *w > 0.0)
            .unwrap_or(0.0);
        (track_width > 0.0).then_some((clamped, ratio, track_width))
    };

    let value_text = move || {
        let pos = display_pos();
        let dur = duration();
        let base = format!("{} of {}", format_time_spoken(pos), format_time_spoken(dur));
        let chapter = controller.item.with(|item| {
            item.as_ref()
                .and_then(|i| chapter_at(&i.chapters, pos).map(|c| c.name.clone()))
        });
        match chapter {
            Some(name) if !name.is_empty() => format!("{base}, {name}"),
            _ => base,
        }
    };

    view! {
        <div
            class=move || {
                if ui.scrubbing.get() {
                    "mh-player-seek mh-player-seek--scrubbing"
                } else {
                    "mh-player-seek"
                }
            }
            node_ref=slider_ref
            role="slider"
            tabindex="0"
            aria-label="Seek timeline"
            aria-valuemin="0"
            aria-valuemax=move || (duration().round() as u64).to_string()
            aria-valuenow=move || (display_pos().round() as u64).to_string()
            aria-valuetext=value_text
            aria-disabled=move || (!can_seek.get()).then_some("true")
            on:pointerdown=on_pointer_down
            on:pointermove=on_pointer_move
            on:pointerup=on_pointer_up
            on:pointercancel=on_pointer_cancel
            on:pointerleave=on_pointer_leave
            on:keydown=on_key_down
            on:focusout=on_focus_out
        >
            {move || {
                let (preview_secs, ratio, track_width) = active_preview()?;
                let (tile, chapter_name, seg_label) = controller.item.with(|item| {
                    let Some(item) = item.as_ref() else {
                        return (None, None, None);
                    };
                    let tile = item
                        .trickplay
                        .as_ref()
                        .and_then(|m| trickplay_tile(m, preview_secs, TRICKPLAY_MAX_WIDTH));
                    let ch = chapter_at(&item.chapters, preview_secs).map(|c| c.name.clone());
                    let ticks = secs_to_ticks(preview_secs);
                    let seg = item
                        .segments
                        .iter()
                        .find(|s| s.start_ticks <= ticks && ticks < s.end_ticks)
                        .map(|s| segment_kind_label(s.kind));
                    (tile, ch, seg)
                });
                let half_w = tile
                    .as_ref()
                    .map_or(76.0, |t| f64::from(t.display_w) * 0.5 + 8.0);
                let left_px = clamp_tooltip_px(ratio, track_width, half_w);
                Some(view! {
                    <div
                        class="mh-player-seek-tip"
                        aria-hidden="true"
                        style:left=format!("{left_px:.1}px")
                    >
                        {tile.map(|t| {
                            view! {
                                <div
                                    class="mh-player-trickplay"
                                    style:width=format!("{}px", t.display_w)
                                    style:height=format!("{}px", t.display_h)
                                    style:background-image=format!("url(\"{}\")", t.sheet_url)
                                    style:background-size=format!("{:.1}px {:.1}px", t.bg_w, t.bg_h)
                                    style:background-position=format!("-{:.1}px -{:.1}px", t.bg_x, t.bg_y)
                                    style:background-repeat="no-repeat"
                                ></div>
                            }
                        })}
                        <div class="mh-player-seek-tip-meta">
                            {chapter_name.map(|name| view! {
                                <span class="mh-player-seek-tip-chapter">{name}</span>
                            })}
                            <span class="mh-player-seek-tip-row">
                                <span class="mh-player-seek-tip-time">{format_time(preview_secs)}</span>
                                {seg_label.map(|label| view! {
                                    <span class="mh-player-seek-tip-seg">{label}</span>
                                })}
                            </span>
                        </div>
                    </div>
                })
            }}

            <div class="mh-player-seek-track" aria-hidden="true">
                {move || {
                    let dur = duration();
                    if dur <= 0.0 {
                        return Vec::new();
                    }
                    controller
                        .buffered
                        .get()
                        .into_iter()
                        .filter_map(|(start, end)| {
                            let s = (start.clamp(0.0, dur) / dur) * 100.0;
                            let e = (end.clamp(0.0, dur) / dur) * 100.0;
                            let w = e - s;
                            (w > 0.05).then(|| {
                                view! {
                                    <span
                                        class="mh-player-seek-buffered"
                                        style:left=format!("{s:.3}%")
                                        style:width=format!("{w:.3}%")
                                    ></span>
                                }
                            })
                        })
                        .collect()
                }}

                <span
                    class="mh-player-seek-fill"
                    style:width=move || format!("{:.3}%", played_pct())
                ></span>

                {move || {
                    let dur = duration();
                    if dur <= 0.0 {
                        return Vec::new();
                    }
                    controller.item.with(|item| {
                        let Some(item) = item.as_ref() else {
                            return Vec::new();
                        };
                        item.chapters
                            .iter()
                            .filter_map(|ch| {
                                let start = ticks_to_secs(ch.start_ticks);
                                (start > 0.5 && start < dur - 0.5).then(|| {
                                    let left = (start / dur * 100.0).clamp(0.0, 100.0);
                                    view! {
                                        <span
                                            class="mh-player-seek-chapter"
                                            style:left=format!("{left:.3}%")
                                        ></span>
                                    }
                                })
                            })
                            .collect()
                    })
                }}
            </div>

            <div class="mh-player-seek-segments" aria-hidden="true">
                {move || {
                    let dur = duration();
                    if dur <= 0.0 {
                        return Vec::new();
                    }
                    controller.item.with(|item| {
                        let Some(item) = item.as_ref() else {
                            return Vec::new();
                        };
                        item.segments
                            .iter()
                            .filter_map(|seg| {
                                let s = (ticks_to_secs(seg.start_ticks).clamp(0.0, dur) / dur) * 100.0;
                                let e = (ticks_to_secs(seg.end_ticks).clamp(0.0, dur) / dur) * 100.0;
                                let w = e - s;
                                (w > 0.1).then(|| {
                                    view! {
                                        <span
                                            class="mh-player-seek-segment"
                                            data-kind=segment_kind_attr(seg.kind)
                                            style:left=format!("{s:.3}%")
                                            style:width=format!("{w:.3}%")
                                        ></span>
                                    }
                                })
                            })
                            .collect()
                    })
                }}
            </div>

            <span
                class="mh-player-seek-thumb"
                aria-hidden="true"
                style:left=move || format!("{:.3}%", played_pct())
            ></span>
        </div>
    }
}
