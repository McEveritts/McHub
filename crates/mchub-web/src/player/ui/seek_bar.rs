//! Accessible seek bar with GPU-composited buffered/played/hover bars, integrated segment lane,
//! chapter ticks, cached ResizeObserver geometry, and zero-teardown hover/keyboard trickplay preview.

use std::cell::{Cell, RefCell};

use leptos::prelude::*;
use mchub_models::{secs_to_ticks, ticks_to_secs};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use web_sys::{KeyboardEvent, PointerEvent, ResizeObserver};

use crate::player::PlayerController;

use super::format::{
    chapter_at, clamp_tooltip_px, format_time, format_time_spoken, segment_kind_attr,
    segment_kind_label, shifted_skip_secs, trickplay_tile, TrickplayTile,
};
use super::state::{set_if_changed, UiState};

const TRICKPLAY_MAX_WIDTH: u32 = 220;

struct TrackResizeGuard {
    observer: ResizeObserver,
    _cb: Closure<dyn FnMut(js_sys::Array)>,
}

impl Drop for TrackResizeGuard {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

#[component]
pub fn SeekBar(controller: PlayerController, ui: UiState, visible: Memo<bool>) -> impl IntoView {
    let slider_ref = NodeRef::<leptos::html::Div>::new();
    // (secs, ratio, track_width)
    let hover_state = RwSignal::new(Option::<(f64, f64, f64)>::None);
    // Cached (left, width) updated by ResizeObserver and pointerenter/pointerdown — zero DOM reads on pointermove.
    let track_rect = StoredValue::new_local(Cell::new((0.0_f64, 0.0_f64)));
    let resize_guard = StoredValue::new_local(Option::<TrackResizeGuard>::None);

    let refresh_track_rect = move || -> Option<(f64, f64)> {
        let el = slider_ref.try_get_untracked().flatten()?;
        let rect = el.get_bounding_client_rect();
        let w = rect.width();
        if w.is_finite() && w > 0.0 {
            let pair = (rect.left(), w);
            let _ = track_rect.try_with_value(|c| c.set(pair));
            Some(pair)
        } else {
            None
        }
    };

    // Observe seek track width changes (window resize, docked panel open/close) without polling.
    Effect::new(move |_| {
        let Some(el) = slider_ref.get() else {
            return;
        };
        let _ = refresh_track_rect();
        let already_observing = resize_guard
            .try_with_value(Option::is_some)
            .unwrap_or(false);
        if already_observing {
            return;
        }
        let cb = Closure::<dyn FnMut(js_sys::Array)>::new(move |_: js_sys::Array| {
            let _ = refresh_track_rect();
        });
        if let Ok(observer) = ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            observer.observe(&el);
            let _ = resize_guard.try_set_value(Some(TrackResizeGuard { observer, _cb: cb }));
        }
    });

    on_cleanup(move || {
        let _ = resize_guard.try_update_value(|slot| slot.take());
        set_if_changed(ui.seek_preview_active, false);
    });

    let duration = Memo::new(move |_| {
        controller
            .duration_secs
            .get()
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(0.0)
    });

    let can_seek = Memo::new(move |_| {
        controller
            .session
            .with(|s| s.as_ref().is_some_and(|s| s.can_seek))
            && duration.get() > 0.0
    });

    // OSD-gated played ratio: when OSD is hidden and not scrubbing, drop subscription to
    // `position_secs` so steady playback causes 0 DOM/style mutations in SeekBar.
    let last_played_ratio = StoredValue::new_local(Cell::new(0.0_f64));
    let played_ratio = Memo::new(move |_| {
        if !visible.get() && !ui.scrubbing.get() {
            return last_played_ratio.with_value(Cell::get);
        }
        let dur = duration.get();
        let ratio = if dur > 0.0 {
            let raw = ui
                .scrub_secs
                .get()
                .unwrap_or_else(|| controller.position_secs.get());
            if raw.is_finite() {
                (raw.clamp(0.0, dur) / dur).clamp(0.0, 1.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        last_played_ratio.with_value(|c| c.set(ratio));
        ratio
    });

    // Whole-second quantized position for ARIA attributes (max 1 Hz, 0 Hz while OSD hidden).
    let last_pos_whole = StoredValue::new_local(Cell::new(0u64));
    let pos_whole_secs = Memo::new(move |_| {
        if !visible.get() && !ui.scrubbing.get() {
            return last_pos_whole.with_value(Cell::get);
        }
        let dur = duration.get();
        let raw = ui
            .scrub_secs
            .get()
            .unwrap_or_else(|| controller.position_secs.get());
        let whole = if dur > 0.0 && raw.is_finite() {
            raw.clamp(0.0, dur).floor() as u64
        } else {
            0
        };
        last_pos_whole.with_value(|c| c.set(whole));
        whole
    });

    let dur_whole_secs = Memo::new(move |_| duration.get().round() as u64);

    let compute_from_client_x = move |client_x: i32| -> Option<(f64, f64, f64)> {
        let dur = controller
            .duration_secs
            .get_untracked()
            .filter(|d| d.is_finite() && *d > 0.0)?;
        let (left, width) = {
            let cached = track_rect.with_value(Cell::get);
            if cached.1 > 0.0 {
                cached
            } else {
                refresh_track_rect()?
            }
        };
        let ratio = ((f64::from(client_x) - left) / width).clamp(0.0, 1.0);
        Some((ratio * dur, ratio, width))
    };

    let on_pointer_enter = move |_| {
        let _ = refresh_track_rect();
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
        let _ = refresh_track_rect();
        if let Some(el) = slider_ref.get_untracked() {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
        if let Some((secs, ratio, width)) = compute_from_client_x(ev.client_x()) {
            set_if_changed(ui.scrubbing, true);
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
            // Mouse/pen pointermove bubbles to root which already bumps OSD once cleanly;
            // only bump explicitly for touch scrubbing (root ignores touch pointermove).
            if ev.pointer_type() == "touch" {
                ui.bump_osd(controller);
            }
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
        set_if_changed(ui.scrubbing, false);
        ui.scrub_secs.set(None);
        set_if_changed(ui.focus_in_osd, false);
        set_if_changed(ui.pointer_down_in_chrome, false);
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
        let dur = duration.get_untracked();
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

    let active_preview = Memo::new(move |_| -> Option<(f64, f64, f64)> {
        if let Some(hover) = hover_state.get() {
            return Some(hover);
        }
        let kbd_secs = ui.kbd_seek_preview.get()?;
        let dur = duration.get();
        if dur <= 0.0 {
            return None;
        }
        let clamped = kbd_secs.clamp(0.0, dur);
        let ratio = (clamped / dur).clamp(0.0, 1.0);
        let cached_w = track_rect.with_value(Cell::get).1;
        let track_width = if cached_w > 0.0 {
            cached_w
        } else {
            refresh_track_rect().map_or(0.0, |(_, w)| w)
        };
        (track_width > 0.0).then_some((clamped, ratio, track_width))
    });

    let preview_active = Memo::new(move |_| active_preview.with(Option::is_some));

    Effect::new(move |_| {
        set_if_changed(ui.seek_preview_active, preview_active.get());
    });

    // Fine-grained Memos inside the preview tooltip: moving the pointer 1px only updates
    // `tip_x` transform, while tile (every 10s), time (every 1s), chapter, and segment stay silent.
    let preview_tile: Memo<Option<TrickplayTile>> = Memo::new(move |_| {
        let (preview_secs, _, _) = active_preview.get()?;
        controller.item.with(|item| {
            item.as_ref()?
                .trickplay
                .as_ref()
                .and_then(|m| trickplay_tile(m, preview_secs, TRICKPLAY_MAX_WIDTH))
        })
    });

    let preview_whole_secs = Memo::new(move |_| {
        active_preview.get().map(|(s, _, _)| {
            if s.is_finite() && s > 0.0 {
                s.floor() as u64
            } else {
                0
            }
        })
    });

    let preview_time_text = Memo::new(move |_| {
        preview_whole_secs
            .get()
            .map(|s| format_time(s as f64))
            .unwrap_or_default()
    });

    let preview_chapter = Memo::new(move |_| -> Option<String> {
        let (preview_secs, _, _) = active_preview.get()?;
        controller.item.with(|item| {
            let name = chapter_at(&item.as_ref()?.chapters, preview_secs)?
                .name
                .trim();
            (!name.is_empty()).then(|| name.to_string())
        })
    });

    let preview_seg = Memo::new(move |_| -> Option<&'static str> {
        let (preview_secs, _, _) = active_preview.get()?;
        let ticks = secs_to_ticks(preview_secs);
        controller.item.with(|item| {
            item.as_ref()?
                .segments
                .iter()
                .find(|s| s.start_ticks <= ticks && ticks < s.end_ticks)
                .map(|s| segment_kind_label(s.kind))
        })
    });

    let tip_x = Memo::new(move |_| -> f64 {
        let Some((_, ratio, track_width)) = active_preview.get() else {
            return 0.0;
        };
        let half_w = preview_tile.with(|t| {
            t.as_ref()
                .map_or(76.0, |t| f64::from(t.display_w) * 0.5 + 8.0)
        });
        clamp_tooltip_px(ratio, track_width, half_w)
    });

    let hover_ratio = Memo::new(move |_| hover_state.get().map(|(_, r, _)| r));
    let hover_tick_x = Memo::new(move |_| hover_state.get().map(|(_, r, w)| r * w));

    // OSD-gated normalized buffered ranges: (start_pct, width_ratio).
    let last_buffered = StoredValue::new_local(RefCell::new(Vec::<(f64, f64)>::new()));
    let buffered_ranges = Memo::new(move |_| -> Vec<(f64, f64)> {
        if !visible.get() && !ui.scrubbing.get() {
            return last_buffered.with_value(|c| c.borrow().clone());
        }
        let dur = duration.get();
        if dur <= 0.0 {
            last_buffered.with_value(|c| c.borrow_mut().clear());
            return Vec::new();
        }
        let next = controller.buffered.with(|ranges| {
            ranges
                .iter()
                .filter_map(|&(start, end)| {
                    let s_ratio = (start.clamp(0.0, dur) / dur).clamp(0.0, 1.0);
                    let e_ratio = (end.clamp(0.0, dur) / dur).clamp(0.0, 1.0);
                    let w_ratio = e_ratio - s_ratio;
                    (w_ratio > 0.0005).then_some((s_ratio * 100.0, w_ratio))
                })
                .collect::<Vec<_>>()
        });
        last_buffered.with_value(|c| *c.borrow_mut() = next.clone());
        next
    });

    let chapter_ticks = Memo::new(move |_| -> Vec<(usize, f64)> {
        let dur = duration.get();
        if dur <= 0.0 {
            return Vec::new();
        }
        controller.item.with(|item| {
            let Some(item) = item.as_ref() else {
                return Vec::new();
            };
            item.chapters
                .iter()
                .enumerate()
                .filter_map(|(idx, ch)| {
                    let start = ticks_to_secs(ch.start_ticks);
                    (start > 0.5 && start < dur - 0.5)
                        .then_some((idx, (start / dur * 100.0).clamp(0.0, 100.0)))
                })
                .collect()
        })
    });

    let segment_bands = Memo::new(move |_| -> Vec<(usize, &'static str, f64, f64)> {
        let dur = duration.get();
        if dur <= 0.0 {
            return Vec::new();
        }
        controller.item.with(|item| {
            let Some(item) = item.as_ref() else {
                return Vec::new();
            };
            item.segments
                .iter()
                .enumerate()
                .filter_map(|(idx, seg)| {
                    let s = (ticks_to_secs(seg.start_ticks).clamp(0.0, dur) / dur) * 100.0;
                    let e = (ticks_to_secs(seg.end_ticks).clamp(0.0, dur) / dur) * 100.0;
                    let w = e - s;
                    (w > 0.1).then_some((idx, segment_kind_attr(seg.kind), s, w))
                })
                .collect()
        })
    });

    let value_text = Memo::new(move |_| {
        let pos = pos_whole_secs.get() as f64;
        let dur = dur_whole_secs.get() as f64;
        let base = format!("{} of {}", format_time_spoken(pos), format_time_spoken(dur));
        let chapter = controller.item.with(|item| {
            item.as_ref()
                .and_then(|i| chapter_at(&i.chapters, pos).map(|c| c.name.clone()))
        });
        match chapter {
            Some(name) if !name.is_empty() => format!("{base}, {name}"),
            _ => base,
        }
    });

    view! {
        <div
            class="mh-player-seek"
            class:mh-player-seek--scrubbing=move || ui.scrubbing.get()
            node_ref=slider_ref
            role="slider"
            tabindex="0"
            aria-label="Seek timeline"
            aria-valuemin="0"
            aria-valuemax=move || dur_whole_secs.get().to_string()
            aria-valuenow=move || pos_whole_secs.get().to_string()
            aria-valuetext=move || value_text.get()
            aria-disabled=move || (!can_seek.get()).then_some("true")
            on:pointerenter=on_pointer_enter
            on:pointerdown=on_pointer_down
            on:pointermove=on_pointer_move
            on:pointerup=on_pointer_up
            on:pointercancel=on_pointer_cancel
            on:pointerleave=on_pointer_leave
            on:keydown=on_key_down
            on:focusout=on_focus_out
        >
            <Show when=move || preview_active.get()>
                <div
                    class="mh-player-seek-tip"
                    aria-hidden="true"
                    style:transform=move || {
                        format!("translate3d({:.1}px, 0, 0) translateX(-50%)", tip_x.get())
                    }
                >
                    <Show when=move || preview_tile.with(Option::is_some)>
                        <div
                            class="mh-player-trickplay"
                            style:width=move || {
                                preview_tile.with(|t| {
                                    t.as_ref()
                                        .map(|x| format!("{}px", x.display_w))
                                        .unwrap_or_default()
                                })
                            }
                            style:height=move || {
                                preview_tile.with(|t| {
                                    t.as_ref()
                                        .map(|x| format!("{}px", x.display_h))
                                        .unwrap_or_default()
                                })
                            }
                            style:background-image=move || {
                                preview_tile.with(|t| {
                                    t.as_ref()
                                        .map(|x| format!("url(\"{}\")", x.sheet_url))
                                        .unwrap_or_default()
                                })
                            }
                            style:background-size=move || {
                                preview_tile.with(|t| {
                                    t.as_ref()
                                        .map(|x| format!("{:.1}px {:.1}px", x.bg_w, x.bg_h))
                                        .unwrap_or_default()
                                })
                            }
                            style:background-position=move || {
                                preview_tile.with(|t| {
                                    t.as_ref()
                                        .map(|x| format!("-{:.1}px -{:.1}px", x.bg_x, x.bg_y))
                                        .unwrap_or_default()
                                })
                            }
                            style:background-repeat="no-repeat"
                        ></div>
                    </Show>
                    <div class="mh-player-seek-tip-meta">
                        <Show when=move || preview_chapter.with(Option::is_some)>
                            <span class="mh-player-seek-tip-chapter">
                                {move || preview_chapter.get().unwrap_or_default()}
                            </span>
                        </Show>
                        <span class="mh-player-seek-tip-row">
                            <span class="mh-player-seek-tip-time">
                                {move || preview_time_text.get()}
                            </span>
                            <Show when=move || preview_seg.get().is_some()>
                                <span class="mh-player-seek-tip-seg">
                                    {move || preview_seg.get().unwrap_or_default()}
                                </span>
                            </Show>
                        </span>
                    </div>
                </div>
            </Show>

            <div class="mh-player-seek-track" aria-hidden="true">
                <For
                    each=move || 0..buffered_ranges.with(Vec::len)
                    key=|idx| *idx
                    let:idx
                >
                    <span
                        class="mh-player-seek-buffered"
                        style:transform=move || {
                            buffered_ranges.with(|list| {
                                list.get(idx).map_or_else(
                                    || "scaleX(0)".to_string(),
                                    |(start_pct, width_ratio)| {
                                        format!(
                                            "translate3d({start_pct:.3}%, 0, 0) scaleX({width_ratio:.5})"
                                        )
                                    },
                                )
                            })
                        }
                    ></span>
                </For>

                <Show when=move || hover_ratio.get().is_some()>
                    <span
                        class="mh-player-seek-hover"
                        style:transform=move || {
                            format!("scaleX({:.5})", hover_ratio.get().unwrap_or(0.0))
                        }
                    ></span>
                </Show>

                <div class="mh-player-seek-segments">
                    <For
                        each=move || segment_bands.get()
                        key=|(idx, kind, s, w)| (*idx, *kind, s.to_bits(), w.to_bits())
                        let:band
                    >
                        {
                            let (_, kind, start_pct, width_pct) = band;
                            view! {
                                <span
                                    class="mh-player-seek-segment"
                                    data-kind=kind
                                    style:left=format!("{start_pct:.3}%")
                                    style:width=format!("{width_pct:.3}%")
                                ></span>
                            }
                        }
                    </For>
                </div>

                <span
                    class="mh-player-seek-fill"
                    style:transform=move || format!("scaleX({:.5})", played_ratio.get())
                ></span>

                <For
                    each=move || chapter_ticks.get()
                    key=|(idx, left)| (*idx, left.to_bits())
                    let:tick
                >
                    {
                        let (_, left_pct) = tick;
                        view! {
                            <span
                                class="mh-player-seek-chapter"
                                style:left=format!("{left_pct:.3}%")
                            ></span>
                        }
                    }
                </For>
            </div>

            <Show when=move || hover_tick_x.get().is_some()>
                <span
                    class="mh-player-seek-hover-tick"
                    aria-hidden="true"
                    style:transform=move || {
                        format!(
                            "translate3d({:.1}px, -50%, 0)",
                            hover_tick_x.get().unwrap_or(0.0)
                        )
                    }
                ></span>
            </Show>

            <span
                class="mh-player-seek-thumb-rail"
                aria-hidden="true"
                style:transform=move || {
                    format!("translate3d({:.3}%, 0, 0)", played_ratio.get() * 100.0)
                }
            >
                <span class="mh-player-seek-thumb"></span>
            </span>
        </div>
    }
}
