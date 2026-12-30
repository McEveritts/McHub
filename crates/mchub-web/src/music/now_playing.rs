//! Full-screen Now Playing sheet (z-index 92) for portrait, landscape and desktop viewports.
//!
//! Renders flat WCAG 2.1 AA artwork-tinted surfaces (`tint.rs`), animated pause-shrinking artwork,
//! scrubber with elapsed/remaining times, transport, volume (hidden on iOS/iPadOS), favourite,
//! track action menu, Add-to-Playlist picker, Lyrics & Queue panels, and Playback Settings.
//! Never touches `<audio>` or JS directly.

use gloo_timers::callback::Interval;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{MusicPlaylistPage, MusicRepeatMode, MusicTrack, MusicTrackFavoriteRequest};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_delete, api_get, api_put, encode_uri_component, event_within};
use crate::icons::{Icon, IconName};
use crate::music::audio_settings::sleep_timer_status_label;
use crate::music::components::{
    close_music_sheet_history, format_duration_ms, navigate_from_music_sheet,
    open_music_sheet_history, ExplicitBadge, MusicArtwork, MusicArtworkShape,
};
use crate::music::credits::{
    active_html_element, focus_first_in, handoff_video_start_secs, prefers_reduced_motion,
    resolve_music_video_id, switch_to_music_video, trap_dialog_focus,
};
use crate::music::lyrics::{track_share_media_ref, MusicLyricsPanel};
use crate::music::mini_player::{
    displayed_position_ms, is_party_controls_locked, is_waiting_for_autoplay, is_waiting_for_host,
};
use crate::music::queue_drawer::{
    format_playing_from, playing_from_href, playing_from_playlist_id, MusicQueueDrawer,
};
use crate::music::state::{
    music_ctx, MusicLoadState, MusicSleepTimer, MusicStationSeed, MusicUiContext,
};
use crate::music::tint::{derive_surface_palette, extract_same_origin_tint, sanitize_hex_tint};
use crate::AppContext;

/// Discrete playback speed options offered in Now Playing.
pub const PLAYBACK_SPEED_OPTIONS: &[f64] = &[0.5, 0.75, 0.85, 1.0, 1.15, 1.25, 1.5, 1.75, 2.0];

/// Sleep timer minute presets offered in Now Playing.
pub const SLEEP_TIMER_MINUTE_PRESETS: &[u32] = &[5, 15, 30, 45, 60];

/// Minimum downward swipe distance (px) to dismiss Now Playing on release.
pub const SWIPE_DISMISS_DISTANCE_PX: f64 = 110.0;

/// Minimum downward flick velocity (px/ms) paired with >= 40px drag to dismiss Now Playing.
pub const SWIPE_DISMISS_VELOCITY_PX_MS: f64 = 0.55;

/// Computes playback progress fraction in `0.0..=1.0`.
pub fn progress_fraction(position_ms: u64, duration_ms: u64) -> f64 {
    if duration_ms == 0 {
        return 0.0;
    }
    (position_ms as f64 / duration_ms as f64).clamp(0.0, 1.0)
}

/// Maps a scrubber fraction (`0.0..=1.0`) back to milliseconds.
pub fn scrub_target_ms(fraction: f64, duration_ms: u64) -> u64 {
    if !fraction.is_finite() || duration_ms == 0 {
        return 0;
    }
    (fraction.clamp(0.0, 1.0) * duration_ms as f64).round() as u64
}

/// Formats remaining time with a leading typographic minus sign (e.g. `−2:16`). Both times are cut
/// to whole seconds first, so elapsed and remaining always add up to the length shown elsewhere.
pub fn format_remaining_ms(position_ms: u64, duration_ms: u64) -> String {
    let rem = (duration_ms / 1000).saturating_sub(position_ms / 1000);
    format!("\u{2212}{}", format_duration_ms(rem * 1000))
}

/// "Playing from" and the name of the source; a phone shows them on two lines.
fn source_label(label: &str) -> impl IntoView {
    let (lead, name) = match label.strip_prefix("Playing from ") {
        Some(name) => (Some("Playing from "), name.to_string()),
        None => (None, label.to_string()),
    };
    view! {
        <span class="mu-np-source-label">
            {lead.map(|l| view! { <span class="mu-np-source-lead">{l}</span> })}
            <span class="mu-np-source-name">{name}</span>
        </span>
    }
}

/// Computes target seek position for scrubber keyboard navigation.
pub fn keyboard_seek_target_ms(
    key: &str,
    shift: bool,
    current_ms: u64,
    duration_ms: u64,
) -> Option<u64> {
    if duration_ms == 0 {
        return None;
    }
    let step: u64 = if shift { 15_000 } else { 5_000 };
    match key {
        "ArrowLeft" | "ArrowDown" => Some(current_ms.saturating_sub(step)),
        "ArrowRight" | "ArrowUp" => Some(current_ms.saturating_add(step).min(duration_ms)),
        "PageDown" => Some(current_ms.saturating_sub(30_000)),
        "PageUp" => Some(current_ms.saturating_add(30_000).min(duration_ms)),
        "Home" => Some(0),
        "End" => Some(duration_ms),
        _ => None,
    }
}

/// Computes target volume (`0.0..=1.0`) for volume slider keyboard navigation.
pub fn keyboard_volume_target(key: &str, current: f64) -> Option<f64> {
    match key {
        "ArrowLeft" | "ArrowDown" => Some((current - 0.05).clamp(0.0, 1.0)),
        "ArrowRight" | "ArrowUp" => Some((current + 0.05).clamp(0.0, 1.0)),
        "PageDown" => Some((current - 0.15).clamp(0.0, 1.0)),
        "PageUp" => Some((current + 0.15).clamp(0.0, 1.0)),
        "Home" => Some(0.0),
        "End" => Some(1.0),
        _ => None,
    }
}

/// Returns `true` when a vertical downward swipe gesture should dismiss Now Playing.
pub fn should_dismiss_swipe(delta_y: f64, velocity_px_per_ms: f64) -> bool {
    delta_y >= SWIPE_DISMISS_DISTANCE_PX
        || (delta_y >= 40.0 && velocity_px_per_ms >= SWIPE_DISMISS_VELOCITY_PX_MS)
}

/// Formats a playback speed multiplier cleanly (`1.0` -> `"1×"`, `1.25` -> `"1.25×"`).
pub fn format_speed_label(rate: f64) -> String {
    let clamped = if rate.is_finite() {
        rate.clamp(0.5, 2.0)
    } else {
        1.0
    };
    let hundredths = (clamped * 100.0).round() as u32;
    if hundredths.is_multiple_of(100) {
        format!("{}\u{00d7}", hundredths / 100)
    } else if hundredths.is_multiple_of(10) {
        format!("{}.{}\u{00d7}", hundredths / 100, (hundredths % 100) / 10)
    } else {
        format!("{}.{:02}\u{00d7}", hundredths / 100, hundredths % 100)
    }
}

/// Formats remaining sleep timer milliseconds as `MM:SS` or `H:MM:SS`.
pub fn format_sleep_remaining_ms(remaining_ms: u64) -> String {
    format_duration_ms(remaining_ms)
}

/// Updates `favorite` or `in_library` flags across every matching queue entry so Mini Player and
/// Now Playing stay synchronized immediately after optimistic actions.
fn patch_track_state_in_queue(
    music: MusicUiContext,
    track_ref: &str,
    mutate: impl Fn(&mut mchub_models::MusicTrackState),
) {
    music.queue.update(|q| {
        for item in &mut q.items {
            if item.track.track_ref == track_ref {
                mutate(&mut item.track.state);
            }
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveSidePanel {
    None,
    Lyrics,
    Queue,
}

/// Interactive scrubber with pointer capture, hover preview, and full keyboard seeking.
#[component]
fn NowPlayingScrubber(
    music: MusicUiContext,
    #[prop(into)] disabled: Signal<bool>,
) -> impl IntoView {
    let track_ref = NodeRef::<leptos::html::Div>::new();
    let dragging = RwSignal::new(false);
    let drag_fraction = RwSignal::new(None::<f64>);

    let fraction_from_client_x = move |client_x: i32| -> Option<f64> {
        let el = track_ref.get_untracked()?;
        let rect = el.get_bounding_client_rect();
        if rect.width() <= 0.0 {
            return None;
        }
        Some(((f64::from(client_x) - rect.left()) / rect.width()).clamp(0.0, 1.0))
    };

    let shown_ms = Memo::new(move |_| {
        let dur = music.duration_ms.get();
        match (dragging.get(), drag_fraction.get()) {
            (true, Some(frac)) => scrub_target_ms(frac, dur),
            _ => {
                let pos = music.position_ms.get();
                let playing = music.playing.get();
                let load_state = music.load_state.get();
                music.queue.with(|q| {
                    let cur_ref = q
                        .current
                        .and_then(|c| q.items.get(c as usize))
                        .map(|e| e.track.track_ref.as_str());
                    music.playback.with(|pb| {
                        let loaded_ref = pb.as_ref().map(|p| p.track_ref.as_str());
                        displayed_position_ms(pos, dur, playing, &load_state, cur_ref, loaded_ref)
                    })
                })
            }
        }
    });

    let shown_pct = Memo::new(move |_| {
        let dur = music.duration_ms.get();
        progress_fraction(shown_ms.get(), dur) * 100.0
    });

    view! {
        <div class="mu-np-scrubber-wrap">
            <div
                class="mu-np-scrubber"
                role="slider"
                tabindex="0"
                data-dragging=move || dragging.get().to_string()
                data-disabled=move || disabled.get().to_string()
                aria-disabled=move || disabled.get().to_string()
                aria-label=move || {
                    if disabled.get() {
                        "Playback position (host-only room)"
                    } else {
                        "Playback position"
                    }
                }
                title=move || {
                    disabled
                        .get()
                        .then_some("Only the host can control this room")
                }
                aria-valuemin="0"
                aria-valuemax=move || (music.duration_ms.get() / 1000).to_string()
                aria-valuenow=move || (shown_ms.get() / 1000).to_string()
                aria-valuetext=move || {
                    format!(
                        "{} of {}",
                        format_duration_ms(shown_ms.get()),
                        format_duration_ms(music.duration_ms.get())
                    )
                }
                on:pointerdown=move |ev: web_sys::PointerEvent| {
                    if ev.button() != 0 || disabled.get_untracked() {
                        return;
                    }
                    ev.stop_propagation();
                    if let Some(el) = ev
                        .current_target()
                        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    {
                        let _ = el.set_pointer_capture(ev.pointer_id());
                    }
                    dragging.set(true);
                    drag_fraction.set(fraction_from_client_x(ev.client_x()));
                }
                on:pointermove=move |ev: web_sys::PointerEvent| {
                    if dragging.get_untracked() {
                        drag_fraction.set(fraction_from_client_x(ev.client_x()));
                    }
                }
                on:pointerup=move |ev: web_sys::PointerEvent| {
                    if dragging.get_untracked() {
                        dragging.set(false);
                        let frac = fraction_from_client_x(ev.client_x())
                            .or_else(|| drag_fraction.get_untracked());
                        drag_fraction.set(None);
                        if !disabled.get_untracked() {
                            if let Some(f) = frac {
                                let target = scrub_target_ms(f, music.duration_ms.get_untracked());
                                music.seek_ms(target);
                            }
                        }
                    }
                }
                on:pointercancel=move |_| {
                    dragging.set(false);
                    drag_fraction.set(None);
                }
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if disabled.get_untracked() {
                        return;
                    }
                    let dur = music.duration_ms.get_untracked();
                    let cur = music.position_ms.get_untracked();
                    if let Some(target) = keyboard_seek_target_ms(&ev.key(), ev.shift_key(), cur, dur) {
                        ev.prevent_default();
                        music.seek_ms(target);
                    }
                }
            >
                <div class="mu-np-scrubber-track" node_ref=track_ref>
                    <div
                        class="mu-np-scrubber-fill"
                        style:width=move || format!("{:.2}%", shown_pct.get())
                    ></div>
                    <div
                        class="mu-np-scrubber-thumb"
                        style:left=move || format!("{:.2}%", shown_pct.get())
                    ></div>
                </div>
            </div>

            <div class="mu-np-times">
                <span class="mu-np-time">{move || format_duration_ms(shown_ms.get())}</span>
                <span class="mu-np-time">
                    {move || format_remaining_ms(shown_ms.get(), music.duration_ms.get())}
                </span>
            </div>
        </div>
    }
}

/// Interactive volume bar (hidden completely on iPhone/iPad).
#[component]
fn NowPlayingVolumeBar(music: MusicUiContext) -> impl IntoView {
    let track_ref = NodeRef::<leptos::html::Div>::new();
    let dragging = RwSignal::new(false);

    let volume_from_client_x = move |client_x: i32| -> Option<f64> {
        let el = track_ref.get_untracked()?;
        let rect = el.get_bounding_client_rect();
        if rect.width() <= 0.0 {
            return None;
        }
        Some(((f64::from(client_x) - rect.left()) / rect.width()).clamp(0.0, 1.0))
    };

    let effective_vol = Memo::new(move |_| {
        if music.muted.get() {
            0.0
        } else {
            music.volume.get().clamp(0.0, 1.0)
        }
    });

    view! {
        <div class="mu-np-volume" aria-label="Volume">
            <button
                type="button"
                class="mu-np-vol-btn"
                aria-label=move || if music.muted.get() || effective_vol.get() <= 0.001 { "Unmute" } else { "Mute" }
                on:click=move |_| music.toggle_mute()
            >
                {move || {
                    let v = effective_vol.get();
                    if v <= 0.001 {
                        view! { <Icon name=IconName::VolumeX class="af-icon--sm" /> }.into_any()
                    } else {
                        view! { <Icon name=IconName::Volume1 class="af-icon--sm" /> }.into_any()
                    }
                }}
            </button>

            <div
                class="mu-np-vol-slider"
                role="slider"
                tabindex="0"
                data-dragging=move || dragging.get().to_string()
                aria-label="Volume"
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow=move || (effective_vol.get() * 100.0).round().to_string()
                aria-valuetext=move || format!("{}%", (effective_vol.get() * 100.0).round() as u32)
                on:pointerdown=move |ev: web_sys::PointerEvent| {
                    if ev.button() != 0 {
                        return;
                    }
                    ev.stop_propagation();
                    if let Some(el) = ev
                        .current_target()
                        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                    {
                        let _ = el.set_pointer_capture(ev.pointer_id());
                    }
                    dragging.set(true);
                    if let Some(v) = volume_from_client_x(ev.client_x()) {
                        music.set_volume(v);
                    }
                }
                on:pointermove=move |ev: web_sys::PointerEvent| {
                    if dragging.get_untracked() {
                        if let Some(v) = volume_from_client_x(ev.client_x()) {
                            music.set_volume(v);
                        }
                    }
                }
                on:pointerup=move |_| dragging.set(false)
                on:pointercancel=move |_| dragging.set(false)
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    let cur = effective_vol.get_untracked();
                    if let Some(next) = keyboard_volume_target(&ev.key(), cur) {
                        ev.prevent_default();
                        music.set_volume(next);
                    }
                }
            >
                <div class="mu-np-vol-track" node_ref=track_ref>
                    <div
                        class="mu-np-vol-fill"
                        style:width=move || format!("{:.1}%", effective_vol.get() * 100.0)
                    ></div>
                    <div
                        class="mu-np-vol-thumb"
                        style:left=move || format!("{:.1}%", effective_vol.get() * 100.0)
                    ></div>
                </div>
            </div>

            <button
                type="button"
                class="mu-np-vol-btn"
                aria-label="Maximum volume"
                on:click=move |_| music.set_volume(1.0)
            >
                <Icon name=IconName::Volume2 class="af-icon--sm" />
            </button>
        </div>
    }
}

/// Zero-prop full-screen Now Playing sheet mounted once inside `<MusicPlayerHost/>`
#[component]
pub fn NowPlayingSheet() -> impl IntoView {
    let Some(music) = music_ctx() else {
        return ().into_any();
    };
    let app = use_context::<AppContext>();

    let sheet_ref = NodeRef::<leptos::html::Div>::new();
    let np_menu_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let trigger_mini_selector = StoredValue::new_local(None::<&'static str>);
    let sheet_history_id = StoredValue::new(None::<u64>);

    let menu_open = RwSignal::new(false);
    let extracted_tint = RwSignal::new(None::<String>);
    let art_img_failed = RwSignal::new(false);
    let fav_busy = RwSignal::new(false);
    let lib_busy = RwSignal::new(false);
    let timer_now_ms = RwSignal::new(js_sys::Date::now() as u64);
    let playlist_title_cache = RwSignal::new(None::<(String, String)>);

    // 1s ticker while Now Playing is open and a timed sleep timer is counting down.
    let sleep_ticker = StoredValue::new_local(None::<Interval>);
    Effect::new(move |_| {
        let should_tick = music.now_playing_open.get()
            && matches!(music.sleep_timer.get(), MusicSleepTimer::UntilEpochMs(_));
        if should_tick {
            timer_now_ms.set(js_sys::Date::now() as u64);
            let iv = Interval::new(1_000, move || {
                let _ = timer_now_ms.try_set(js_sys::Date::now() as u64);
            });
            sleep_ticker.set_value(Some(iv));
        } else {
            sleep_ticker.set_value(None);
        }
    });
    on_cleanup(move || sleep_ticker.set_value(None));

    // Swipe-down gesture state.
    let swipe_start_y = StoredValue::new(None::<(f64, f64)>);
    let swipe_offset_px = RwSignal::new(0.0f64);

    let current_entry = Memo::new(move |_| {
        music.queue.with(|q| {
            let idx = q.current? as usize;
            q.items.get(idx).cloned()
        })
    });

    let current_track =
        Memo::new(move |_| current_entry.with(|e| e.as_ref().map(|x| x.track.clone())));

    let current_track_ref =
        Memo::new(move |_| current_track.with(|t| t.as_ref().map(|x| x.track_ref.clone())));

    let playing_from = Memo::new(move |_| {
        current_entry.with(|entry| match entry {
            Some(e) => {
                if let Some(pid) = playing_from_playlist_id(&e.source) {
                    if let Some((cached_id, title)) = playlist_title_cache.get() {
                        if cached_id == pid && !title.trim().is_empty() {
                            return format!("Playing from {}", title.trim());
                        }
                    }
                }
                format_playing_from(&e.source, Some(&e.track))
            }
            None => "Now Playing".to_string(),
        })
    });

    let playing_from_link = Memo::new(move |_| {
        current_entry.with(|entry| {
            entry
                .as_ref()
                .and_then(|e| playing_from_href(&e.source, Some(&e.track)))
        })
    });

    let is_shuffled = Memo::new(move |_| music.queue.with(|q| q.shuffle));
    let repeat_mode = Memo::new(move |_| music.queue.with(|q| q.repeat));

    // Resolve playlist title once when playing from a playlist so the header shows its real name.
    Effect::new(move |_| {
        if !music.now_playing_open.get() {
            return;
        }
        let pid = current_entry.with(|entry| {
            entry
                .as_ref()
                .and_then(|e| playing_from_playlist_id(&e.source))
                .map(str::to_string)
        });
        let Some(pid) = pid else {
            return;
        };
        if pid == "favorites" {
            return;
        }
        let already_cached =
            playlist_title_cache.with_untracked(|c| c.as_ref().is_some_and(|(id, _)| id == &pid));
        if already_cached {
            return;
        }
        let pid_req = pid.clone();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/{}?limit=1",
                encode_uri_component(&pid_req)
            );
            if let Ok(page) = api_get::<MusicPlaylistPage>(&url).await {
                let title = page.playlist.title.trim().to_string();
                if !title.is_empty() {
                    let _ = playlist_title_cache.try_set(Some((pid_req, title)));
                }
            }
        });
    });

    let navigate_from_sheet = move |href: String| {
        if let Some(a) = app {
            navigate_from_music_sheet(&a, &href);
        } else {
            music.close_now_playing();
        }
    };

    // Reset per-track art failure and extracted canvas tint when the active track changes.
    Effect::new(move |_| {
        let _ = current_track_ref.get();
        art_img_failed.set(false);
        extracted_tint.set(None);
        menu_open.set(false);
    });

    // Focus trap setup, shared back-stack registration & focus restoration on open / close.
    // `<MusicPlayerHost/>` unmounts `<MusicMiniPlayer/>` while `mode == Full` and remounts it
    // on close, so if the opener was inside `.mu-mini-player` we restore focus to the remounted
    // mini-player button on the next tick.
    Effect::new(move |prev: Option<bool>| {
        let open = music.now_playing_open.get();
        if open && prev != Some(true) {
            let id = open_music_sheet_history(move |navigating_away| {
                let _ = sheet_history_id.try_set_value(None);
                if navigating_away {
                    let _ = trigger_el.try_set_value(None);
                    let _ = trigger_mini_selector.try_set_value(None);
                }
                music.close_now_playing();
            });
            let _ = sheet_history_id.try_set_value(id);
            let active = active_html_element();
            let mini_sel = active.as_ref().and_then(|el| {
                let in_mini = el.closest(".mu-mini-player").ok().flatten().is_some();
                if !in_mini {
                    return None;
                }
                if el.get_attribute("aria-label").as_deref() == Some("Playing Next queue") {
                    Some(".mu-mini-player button[aria-label='Playing Next queue']")
                } else {
                    Some(".mu-mini-track")
                }
            });
            trigger_el.set_value(active);
            trigger_mini_selector.set_value(mini_sel);
            swipe_offset_px.set(0.0);
            swipe_start_y.set_value(None);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if music.now_playing_open.try_get_untracked().unwrap_or(false) {
                    if let Some(el) = sheet_ref.try_get_untracked().flatten() {
                        focus_first_in(el.as_ref());
                    }
                }
            });
        } else if !open && prev == Some(true) {
            if let Some(id) = sheet_history_id.try_get_value().flatten() {
                let _ = sheet_history_id.try_set_value(None);
                close_music_sheet_history(id);
            }
            menu_open.set(false);
            music.audio_settings_open.set(false);
            music.queue_drawer_open.set(false);
            music.lyrics_open.set(false);
            swipe_offset_px.set(0.0);
            swipe_start_y.set_value(None);
            let connected_el = trigger_el
                .try_get_value()
                .flatten()
                .filter(|el| el.is_connected());
            let _ = trigger_el.try_set_value(None);
            let fallback_sel = trigger_mini_selector.try_get_value().flatten();
            let _ = trigger_mini_selector.try_set_value(None);
            if let Some(el) = connected_el {
                let _ = el.focus();
            } else if let Some(sel) = fallback_sel {
                spawn_local(async move {
                    TimeoutFuture::new(0).await;
                    if !music.now_playing_open.try_get_untracked().unwrap_or(false) {
                        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
                            let target =
                                doc.query_selector(sel).ok().flatten().or_else(|| {
                                    doc.query_selector(".mu-mini-track").ok().flatten()
                                });
                            if let Some(html) =
                                target.and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
                            {
                                let _ = html.focus();
                            }
                        }
                    }
                });
            }
        }
        open
    });

    on_cleanup(move || {
        if let Some(id) = sheet_history_id.try_get_value().flatten() {
            let _ = sheet_history_id.try_set_value(None);
            close_music_sheet_history(id);
        }
    });

    // If the mini-player Queue button opens Now Playing while Lyrics was previously open,
    // yield Lyrics so Queue is shown immediately.
    Effect::new(move |prev_queue: Option<bool>| {
        let q = music.queue_drawer_open.get();
        if q && prev_queue != Some(true) && music.lyrics_open.get_untracked() {
            music.lyrics_open.set(false);
        }
        q
    });

    // Dismiss the overflow menu on outside pointerdown.
    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if menu_open.get_untracked() && !event_within(&ev, ".mu-np-menu-anchor") {
            menu_open.set(false);
        }
    });
    on_cleanup(move || outside_handle.remove());

    let side_panel = Memo::new(move |_| {
        if music.lyrics_open.get() {
            ActiveSidePanel::Lyrics
        } else if music.queue_drawer_open.get() {
            ActiveSidePanel::Queue
        } else {
            ActiveSidePanel::None
        }
    });

    let palette = Memo::new(move |_| {
        let raw_tint = extracted_tint.get().or_else(|| {
            current_track.with(|t| {
                t.as_ref()
                    .and_then(|trk| trk.art.as_ref())
                    .and_then(|a| a.tint.as_deref())
                    .and_then(sanitize_hex_tint)
            })
        });
        derive_surface_palette(raw_tint.as_deref())
    });

    let toggle_favorite = move |track: MusicTrack| {
        if fav_busy.get_untracked() {
            return;
        }
        fav_busy.set(true);
        let tref = track.track_ref.clone();
        let next_fav = !track.state.favorite;
        let prev_in_lib = track.state.in_library;
        let add_to_lib = next_fav
            && music
                .prefs
                .with_untracked(|p| p.prefs.add_favorites_to_library);

        patch_track_state_in_queue(music, &tref, |st| {
            st.favorite = next_fav;
            if add_to_lib {
                st.in_library = true;
            }
        });

        spawn_local(async move {
            let url = format!(
                "/api/hub/music/tracks/{}/favorite",
                encode_uri_component(&tref)
            );
            let req = MusicTrackFavoriteRequest { favorite: next_fav };
            let res = api_put::<_, serde_json::Value>(&url, &req).await;
            let _ = fav_busy.try_set(false);
            if let Err(err) = res {
                patch_track_state_in_queue(music, &tref, |st| {
                    st.favorite = !next_fav;
                    st.in_library = prev_in_lib;
                });
                if let Some(a) = app {
                    a.show_toast("bad", err.message);
                }
            }
        });
    };

    let toggle_library = move |track: MusicTrack| {
        if lib_busy.get_untracked() {
            return;
        }
        lib_busy.set(true);
        let tref = track.track_ref.clone();
        let next_in_lib = !track.state.in_library;
        patch_track_state_in_queue(music, &tref, |st| {
            st.in_library = next_in_lib;
        });

        spawn_local(async move {
            let url = format!(
                "/api/hub/music/library/tracks/{}",
                encode_uri_component(&tref)
            );
            let res = if next_in_lib {
                api_put::<_, serde_json::Value>(&url, &serde_json::json!({})).await
            } else {
                api_delete::<serde_json::Value>(&url).await
            };
            let _ = lib_busy.try_set(false);
            match res {
                Ok(_) => {
                    if let Some(a) = app {
                        a.show_toast(
                            "ok",
                            if next_in_lib {
                                "Added to Library."
                            } else {
                                "Removed from Library."
                            },
                        );
                    }
                }
                Err(err) => {
                    patch_track_state_in_queue(music, &tref, |st| {
                        st.in_library = !next_in_lib;
                    });
                    if let Some(a) = app {
                        a.show_toast("bad", err.message);
                    }
                }
            }
        });
    };

    let has_child_modal = move || {
        music.audio_settings_open.get_untracked()
            || music.add_to_playlist.with_untracked(Option::is_some)
            || music.credits_track.with_untracked(Option::is_some)
            || app.is_some_and(|a| a.music_share.with_untracked(Option::is_some))
    };

    let is_offline = RwSignal::new(web_sys::window().is_some_and(|w| !w.navigator().on_line()));
    let online_handle = window_event_listener(leptos::ev::online, move |_| {
        is_offline.set(false);
    });
    let offline_handle = window_event_listener(leptos::ev::offline, move |_| {
        is_offline.set(true);
    });
    on_cleanup(move || {
        online_handle.remove();
        offline_handle.remove();
    });

    let in_party = Memo::new(move |_| music.party.with(Option::is_some));
    let party_controls_locked = Memo::new(move |_| {
        let me = app.and_then(|a| {
            a.session
                .with(|s| s.as_ref().map(|sess| sess.user.id.clone()))
        });
        music
            .party
            .with(|p| is_party_controls_locked(p.as_ref(), me.as_deref()))
    });
    let waiting_for_host = Memo::new(move |_| {
        let me = app.and_then(|a| {
            a.session
                .with(|s| s.as_ref().map(|sess| sess.user.id.clone()))
        });
        let paused_here = music.party_local_hold.get();
        music
            .party
            .with(|p| is_waiting_for_host(p.as_ref(), me.as_deref(), paused_here))
    });

    // Play button reflects `wants_to_play` while loading or waiting for autoplay so it never looks
    // paused or stuck.
    let waiting_for_autoplay = Memo::new(move |_| {
        is_waiting_for_autoplay(
            music.playing.get(),
            music.wants_to_play.get(),
            music.buffering.get(),
            music.autoplay_loading.get(),
            music.queue_ended.get(),
            &music.load_state.get(),
        )
    });

    // When Now Playing is open and already displays a playback failure, suppress the duplicate
    // error toast fired by `MusicUiContext` so the listener sees the message once.
    Effect::new(move |_| {
        let Some(a) = app else {
            return;
        };
        if !music.now_playing_open.get() || current_track.with(Option::is_none) {
            return;
        }
        let failed_msg = match music.load_state.get() {
            MusicLoadState::Failed(msg) => Some(msg),
            _ => None,
        };
        let autoplay_blocked = music.autoplay_blocked.get();
        let duplicate = a.toast.with(|slot| {
            let Some(item) = slot.as_ref() else {
                return false;
            };
            if let Some(ref msg) = failed_msg {
                if item.message == *msg {
                    return true;
                }
            }
            autoplay_blocked && item.message.contains("Press Play to start")
        });
        if duplicate {
            a.dismiss_toast();
        }
    });

    let is_loading_to_play = Memo::new(move |_| {
        music.wants_to_play.get()
            && !music.playing.get()
            && (matches!(music.load_state.get(), MusicLoadState::Loading)
                || music.buffering.get()
                || waiting_for_autoplay.get())
    });

    let is_play_engaged = Memo::new(move |_| music.playing.get() || is_loading_to_play.get());

    let toggle_play_intent = move || {
        if is_play_engaged.get_untracked() {
            music.pause();
        } else {
            music.play();
        }
    };

    view! {
        <Show when=move || music.now_playing_open.get()>
            <div
                node_ref=sheet_ref
                class="mu-np-sheet"
                role="dialog"
                aria-modal="true"
                aria-label="Now Playing"
                tabindex="-1"
                data-panel=move || match side_panel.get() {
                    ActiveSidePanel::None => "none",
                    ActiveSidePanel::Lyrics => "lyrics",
                    ActiveSidePanel::Queue => "queue",
                }
                data-swiping=move || (swipe_offset_px.get() > 0.5).to_string()
                style:--mu-np-bg=move || palette.with(|p| p.bg.clone())
                style:--mu-np-surface=move || palette.with(|p| p.surface.clone())
                style:--mu-np-surface-hover=move || palette.with(|p| p.surface_hover.clone())
                style:--mu-np-border=move || palette.with(|p| p.border.clone())
                style:--mu-np-fg=move || palette.with(|p| p.fg.clone())
                style:--mu-np-fg-muted=move || palette.with(|p| p.fg_muted.clone())
                style:--mu-np-dim=move || palette.with(|p| p.dim.clone())
                style:--mu-np-accent=move || palette.with(|p| p.accent.clone())
                style:--mu-np-accent-fg=move || palette.with(|p| p.accent_fg.clone())
                style:--mu-np-drag-y=move || format!("{:.1}px", swipe_offset_px.get())
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if has_child_modal() {
                        return;
                    }
                    if ev.key() == "Escape" {
                        ev.prevent_default();
                        ev.stop_propagation();
                        if menu_open.get_untracked() {
                            menu_open.set(false);
                        } else {
                            music.close_now_playing();
                        }
                        return;
                    }
                    if let Some(el) = sheet_ref.get_untracked() {
                        trap_dialog_focus(&ev, el.as_ref());
                    }
                }
            >
                // Top chrome & swipe-down dismiss bar.
                <header
                    class="mu-np-header"
                    on:pointerdown=move |ev: web_sys::PointerEvent| {
                        if ev.button() != 0 {
                            return;
                        }
                        // Never hijack button clicks inside the header.
                        if event_within(&ev, "button, a, input") {
                            return;
                        }
                        if let Some(el) = ev
                            .current_target()
                            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                        {
                            let _ = el.set_pointer_capture(ev.pointer_id());
                        }
                        swipe_start_y.set_value(Some((f64::from(ev.client_y()), js_sys::Date::now())));
                    }
                    on:pointermove=move |ev: web_sys::PointerEvent| {
                        if let Some((start_y, _)) = swipe_start_y.get_value() {
                            let dy = (f64::from(ev.client_y()) - start_y).max(0.0);
                            if !prefers_reduced_motion() {
                                swipe_offset_px.set(dy);
                            }
                        }
                    }
                    on:pointerup=move |ev: web_sys::PointerEvent| {
                        if let Some((start_y, start_t)) = swipe_start_y.get_value() {
                            let dy = (f64::from(ev.client_y()) - start_y).max(0.0);
                            let dt = (js_sys::Date::now() - start_t).max(1.0);
                            let velocity = dy / dt;
                            swipe_start_y.set_value(None);
                            swipe_offset_px.set(0.0);
                            if should_dismiss_swipe(dy, velocity) {
                                music.close_now_playing();
                            }
                        }
                    }
                    on:pointercancel=move |_| {
                        swipe_start_y.set_value(None);
                        swipe_offset_px.set(0.0);
                    }
                >
                    <button
                        type="button"
                        class="mu-np-icon-btn"
                        aria-label="Close Now Playing"
                        on:click=move |_| music.close_now_playing()
                    >
                        <Icon name=IconName::ChevronDown class="af-icon" />
                    </button>

                    <div class="mu-np-header-center">
                        <span class="mu-np-grabber" aria-hidden="true"></span>
                        {move || {
                            let label = playing_from.get();
                            match playing_from_link.get() {
                                Some(href) => {
                                    let title_attr = label.clone();
                                    let aria = format!("Open {label}");
                                    view! {
                                        <button
                                            type="button"
                                            class="mu-np-source-btn"
                                            title=title_attr
                                            aria-label=aria
                                            on:click=move |_| navigate_from_sheet(href.clone())
                                        >
                                            {source_label(&label)}
                                            <Icon name=IconName::ChevronRight class="af-icon--xs" />
                                        </button>
                                    }
                                    .into_any()
                                }
                                None => {
                                    let title_attr = label.clone();
                                    view! {
                                        <span class="mu-np-source-plain" title=title_attr>
                                            {source_label(&label)}
                                        </span>
                                    }
                                    .into_any()
                                }
                            }
                        }}
                        <div class="mu-np-status-chips">
                            {move || {
                                music.party.get().map(|room| {
                                    let count = room.participants.len();
                                    let aria = format!("Open Listen Together room, {count} listening");
                                    view! {
                                        <button
                                            type="button"
                                            class="mu-np-party-pill"
                                            aria-label=aria
                                            title="Open Listen Together room"
                                            on:click=move |_| {
                                                navigate_from_sheet("/music/friends".to_string());
                                            }
                                        >
                                            <Icon name=IconName::Users class="af-icon--xs" />
                                            <span>{format!("Together · {count}")}</span>
                                        </button>
                                    }
                                })
                            }}
                            {move || {
                                sleep_timer_status_label(music.sleep_timer.get(), timer_now_ms.get()).map(
                                    |lbl| {
                                        let aria = format!("Sleep timer: {lbl}. Open playback settings.");
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-np-party-pill"
                                                aria-label=aria
                                                on:click=move |_| music.audio_settings_open.set(true)
                                            >
                                                <Icon name=IconName::Timer class="af-icon--xs" />
                                                <span>{lbl}</span>
                                            </button>
                                        }
                                    },
                                )
                            }}
                            {move || {
                                let rate = music.playback_rate.get();
                                (!in_party.get() && (rate - 1.0).abs() >= 0.01).then(|| {
                                    let lbl = format_speed_label(rate);
                                    let aria = format!("Playback speed {lbl}. Open playback settings.");
                                    view! {
                                        <button
                                            type="button"
                                            class="mu-np-party-pill"
                                            aria-label=aria
                                            on:click=move |_| music.audio_settings_open.set(true)
                                        >
                                            <Icon name=IconName::Gauge class="af-icon--xs" />
                                            <span>{lbl}</span>
                                        </button>
                                    }
                                })
                            }}
                        </div>
                    </div>

                    <div class="mu-np-menu-anchor">
                        <button
                            type="button"
                            class="mu-np-icon-btn"
                            aria-label="More song actions"
                            aria-haspopup="menu"
                            aria-expanded=move || menu_open.get().to_string()
                            on:click=move |_| menu_open.update(|v| *v = !*v)
                        >
                            <Icon name=IconName::MoreHorizontal class="af-icon" />
                        </button>

                        <Show when=move || menu_open.get()>
                            {move || {
                                current_track.get().map(|track| {
                                    let trk_lib = track.clone();
                                    let trk_fav = track.clone();
                                    let trk_pl = track.clone();
                                    let trk_cred = track.clone();
                                    let trk_station = track.track_ref.clone();
                                    let trk_share = track.clone();
                                    let in_lib = track.state.in_library;
                                    let is_fav = track.state.favorite;
                                    let album_id = track.album.as_ref().and_then(|a| a.id.clone());
                                    let primary_artist_id = track.artists.iter().find_map(|a| a.id.clone());
                                    let mv_id = music.playback.with(|pb| resolve_music_video_id(&track, pb.as_ref()));

                                    view! {
                                        <div
                                            node_ref=np_menu_ref
                                            class="mu-np-menu"
                                            role="menu"
                                            aria-label="Song actions"
                                        >
                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    toggle_library(trk_lib.clone());
                                                }
                                            >
                                                <Icon name=if in_lib { IconName::Trash2 } else { IconName::Plus } class="af-icon--sm" />
                                                <span>{if in_lib { "Remove from Library" } else { "Add to Library" }}</span>
                                            </button>

                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    toggle_favorite(trk_fav.clone());
                                                }
                                            >
                                                <Icon name=if is_fav { IconName::HeartOff } else { IconName::Heart } class="af-icon--sm" />
                                                <span>{if is_fav { "Undo Favorite" } else { "Favorite" }}</span>
                                            </button>

                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    music.open_add_to_playlist(vec![trk_pl.clone()]);
                                                }
                                            >
                                                <Icon name=IconName::ListPlus class="af-icon--sm" />
                                                <span>"Add to Playlist"</span>
                                            </button>

                                            <div class="mu-np-menu-sep" role="separator"></div>

                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    music.credits_track.set(Some(trk_cred.clone()));
                                                }
                                            >
                                                <Icon name=IconName::Info class="af-icon--sm" />
                                                <span>"View Credits & Song Info"</span>
                                            </button>

                                            {album_id.map(|aid| view! {
                                                <button
                                                    type="button"
                                                    role="menuitem"
                                                    class="mu-np-menu-item"
                                                    on:click=move |_| {
                                                        menu_open.set(false);
                                                        navigate_from_sheet(format!(
                                                            "/music/album/{}",
                                                            encode_uri_component(&aid)
                                                        ));
                                                    }
                                                >
                                                    <Icon name=IconName::Disc3 class="af-icon--sm" />
                                                    <span>"Go to Album"</span>
                                                </button>
                                            })}

                                            {primary_artist_id.map(|art_id| view! {
                                                <button
                                                    type="button"
                                                    role="menuitem"
                                                    class="mu-np-menu-item"
                                                    on:click=move |_| {
                                                        menu_open.set(false);
                                                        navigate_from_sheet(format!(
                                                            "/music/artist/{}",
                                                            encode_uri_component(&art_id)
                                                        ));
                                                    }
                                                >
                                                    <Icon name=IconName::User class="af-icon--sm" />
                                                    <span>"Go to Artist"</span>
                                                </button>
                                            })}

                                            {mv_id.map(|vid| view! {
                                                <button
                                                    type="button"
                                                    role="menuitem"
                                                    class="mu-np-menu-item"
                                                    on:click=move |_| {
                                                        menu_open.set(false);
                                                        let start = handoff_video_start_secs(
                                                            music.position_ms.get_untracked(),
                                                            music.duration_ms.get_untracked(),
                                                        );
                                                        switch_to_music_video(&vid, start);
                                                    }
                                                >
                                                    <Icon name=IconName::Video class="af-icon--sm" />
                                                    <span>"Switch to Music Video"</span>
                                                </button>
                                            })}

                                            <div class="mu-np-menu-sep" role="separator"></div>

                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    music.start_station(MusicStationSeed::Track(trk_station.clone()));
                                                }
                                            >
                                                <Icon name=IconName::Radio class="af-icon--sm" />
                                                <span>"Start Station"</span>
                                            </button>

                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    let mref = track_share_media_ref(&trk_share);
                                                    if let Some(a) = app {
                                                        a.open_discuss_with_media_ref_and_body(mref, None);
                                                    } else {
                                                        music.close_now_playing();
                                                    }
                                                }
                                            >
                                                <Icon name=IconName::Share2 class="af-icon--sm" />
                                                <span>"Share Song to Chat"</span>
                                            </button>

                                            <div class="mu-np-menu-sep" role="separator"></div>

                                            <div class="mu-np-menu-section" role="group" aria-label="Quick sleep timer">
                                                <span class="mu-np-menu-section-label">
                                                    <Icon name=IconName::Timer class="af-icon--xs" />
                                                    <span>"Sleep Timer"</span>
                                                </span>
                                                <div class="mu-np-menu-chips">
                                                    <button
                                                        type="button"
                                                        class="mu-np-menu-chip"
                                                        data-active=move || (music.sleep_timer.get() == MusicSleepTimer::Off).to_string()
                                                        on:click=move |_| {
                                                            music.set_sleep_timer(MusicSleepTimer::Off);
                                                            menu_open.set(false);
                                                        }
                                                    >
                                                        "Off"
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="mu-np-menu-chip"
                                                        on:click=move |_| {
                                                            let target = (js_sys::Date::now() as u64).saturating_add(15 * 60_000);
                                                            music.set_sleep_timer(MusicSleepTimer::UntilEpochMs(target));
                                                            menu_open.set(false);
                                                        }
                                                    >
                                                        "15m"
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="mu-np-menu-chip"
                                                        on:click=move |_| {
                                                            let target = (js_sys::Date::now() as u64).saturating_add(30 * 60_000);
                                                            music.set_sleep_timer(MusicSleepTimer::UntilEpochMs(target));
                                                            menu_open.set(false);
                                                        }
                                                    >
                                                        "30m"
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class="mu-np-menu-chip"
                                                        data-active=move || (music.sleep_timer.get() == MusicSleepTimer::EndOfTrack).to_string()
                                                        on:click=move |_| {
                                                            music.set_sleep_timer(MusicSleepTimer::EndOfTrack);
                                                            menu_open.set(false);
                                                        }
                                                    >
                                                        "Song end"
                                                    </button>
                                                </div>
                                            </div>

                                            <div class="mu-np-menu-section" role="group" aria-label="Playback speed">
                                                <span class="mu-np-menu-section-label">
                                                    <Icon name=IconName::Gauge class="af-icon--xs" />
                                                    <span>
                                                        {move || {
                                                            if in_party.get() {
                                                                "Speed (room)"
                                                            } else {
                                                                "Speed"
                                                            }
                                                        }}
                                                    </span>
                                                </span>
                                                <div class="mu-np-menu-chips">
                                                    {[0.75f64, 1.0, 1.25, 1.5]
                                                        .into_iter()
                                                        .map(|rate| {
                                                            let lbl = format_speed_label(rate);
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="mu-np-menu-chip"
                                                                    disabled=move || in_party.get()
                                                                    data-active=move || (!in_party.get() && (music.playback_rate.get() - rate).abs() < 0.01).to_string()
                                                                    on:click=move |_| {
                                                                        music.set_playback_rate(rate);
                                                                        menu_open.set(false);
                                                                    }
                                                                >
                                                                    {lbl}
                                                                </button>
                                                            }
                                                        })
                                                        .collect_view()}
                                                </div>
                                            </div>

                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    music.audio_settings_open.set(true);
                                                }
                                            >
                                                <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                                                <span>"Playback…"</span>
                                            </button>

                                            <div class="mu-np-menu-sep" role="separator"></div>

                                            <button
                                                type="button"
                                                role="menuitem"
                                                class="mu-np-menu-item mu-np-menu-item--danger"
                                                on:click=move |_| {
                                                    menu_open.set(false);
                                                    music.close_player();
                                                }
                                            >
                                                <Icon name=IconName::X class="af-icon--sm" />
                                                <span>"Stop and Close Player"</span>
                                            </button>
                                        </div>
                                    }
                                })
                            }}
                        </Show>
                    </div>
                </header>

                // Status banners: offline, playback failure, or 4h still-listening check.
                <Show when=move || is_offline.get()>
                    <div class="mu-np-banner" role="status">
                        <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                        <span>"You're offline. This song keeps playing as far as it is loaded."</span>
                    </div>
                </Show>

                {move || {
                    if current_track.with(Option::is_some) {
                        return None;
                    }
                    match music.load_state.get() {
                        MusicLoadState::Failed(msg) => Some(view! {
                            <div class="mu-np-banner" role="status">
                                <span class="mu-np-banner-msg mu-np-error-text">{msg}</span>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--xs"
                                    on:click=move |_| music.retry_current()
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--xs" />
                                    <span>"Retry"</span>
                                </button>
                            </div>
                        }),
                        _ => None,
                    }
                }}

                <Show when=move || waiting_for_autoplay.get()>
                    <div class="mu-np-banner" role="status" aria-live="polite">
                        <span class="mh-spinner" aria-hidden="true"></span>
                        <span class="mu-np-banner-msg">"Finding similar songs…"</span>
                    </div>
                </Show>

                <Show when=move || in_party.get() && music.party_local_hold.get()>
                    <div class="mu-np-banner" role="status">
                        <Icon name=IconName::Users class="af-icon--sm" />
                        <span class="mu-np-banner-msg">"Paused on this device. The Listen Together room continues."</span>
                        <button
                            type="button"
                            class="af-v2-btn-primary"
                            on:click=move |_| music.play()
                        >
                            "Rejoin"
                        </button>
                    </div>
                </Show>

                <Show when=move || music.still_listening.get()>
                    <div class="mu-np-banner" role="alertdialog" aria-label="Still listening check">
                        <Icon name=IconName::Headphones class="af-icon--sm" />
                        <span class="mu-np-banner-msg">"Are you still listening? Playback paused after 4 hours."</span>
                        <button
                            type="button"
                            class="af-v2-btn-primary"
                            on:click=move |_| music.confirm_still_listening()
                        >
                            "Continue"
                        </button>
                    </div>
                </Show>

                // Main responsive stage (single-column portrait, side-by-side landscape/desktop).
                <div class="mu-np-stage">
                    {move || match current_track.get() {
                        None => view! {
                            <div class="mu-np-empty">
                                <Icon name=IconName::Music class="af-icon--lg" />
                                <p class="mu-np-empty-title">"Nothing Playing"</p>
                                <p class="mu-np-empty-hint">"Choose a song, album, or station to start listening."</p>
                                <button
                                    type="button"
                                    class="af-v2-btn-primary"
                                    on:click=move |_| music.close_now_playing()
                                >
                                    "Browse Music"
                                </button>
                            </div>
                        }.into_any(),
                        Some(track) => {
                            let title = track.title.clone();
                            let title_tooltip = title.clone();
                            let title_compact_alt = title.clone();
                            let artist_display = track.artist_display();
                            let artist_tooltip = artist_display.clone();
                            let track_artists = track.artists.clone();
                            let track_art_compact = track.art.clone();
                            let art_url = track
                                .art
                                .as_ref()
                                .map(|a| a.url.trim().to_string())
                                .filter(|u| !u.is_empty());
                            let art_alt = title.clone();
                            let explicit = track.explicit;
                            let unavailable = track.state.unavailable;
                            let is_fav = track.state.favorite;
                            let trk_fav = track.clone();
                            let trk_ref_link = track.track_ref.clone();

                            view! {
                                <div class="mu-np-primary">
                                    // Artwork stage (shrinks smoothly when paused; hidden in compact portrait sub-panel).
                                    <div
                                        class="mu-np-art-stage"
                                        data-playing=move || is_play_engaged.get().to_string()
                                        data-unavailable=unavailable.to_string()
                                    >
                                        <div class="mu-np-art-frame">
                                            {move || match (&art_url, art_img_failed.get()) {
                                                (Some(src), false) => view! {
                                                    <img
                                                        class="mu-np-art-img"
                                                        src=src.clone()
                                                        alt=art_alt.clone()
                                                        on:load=move |ev: web_sys::Event| {
                                                            if let Some(img) = ev
                                                                .target()
                                                                .and_then(|t| t.dyn_into::<web_sys::HtmlImageElement>().ok())
                                                            {
                                                                if let Some(hex) = extract_same_origin_tint(&img) {
                                                                    extracted_tint.set(Some(hex));
                                                                }
                                                            }
                                                        }
                                                        on:error=move |_| art_img_failed.set(true)
                                                    />
                                                }.into_any(),
                                                _ => view! {
                                                    <div class="mu-np-art-fallback" aria-hidden="true">
                                                        <Icon name=IconName::Music class="af-icon--lg" />
                                                    </div>
                                                }.into_any(),
                                            }}
                                        </div>
                                    </div>

                                    // Compact track identity strip + favourite button.
                                    <div class="mu-np-identity">
                                        <span class="mu-np-compact-art">
                                            <MusicArtwork
                                                art=track_art_compact
                                                alt=title_compact_alt
                                                size=44
                                                shape=MusicArtworkShape::Square
                                                thumb=true
                                            />
                                        </span>
                                        <div class="mu-np-identity-copy">
                                            <div class="mu-np-title-row">
                                                <h1 class="mu-np-title" title=title_tooltip>{title}</h1>
                                                {explicit.then(|| view! { <ExplicitBadge /> })}
                                            </div>

                                            {
                                                let artist_display_for_row = artist_display.clone();
                                                let artist_tooltip_for_row = artist_tooltip.clone();
                                                let track_artists_for_row = track_artists.clone();
                                                move || {
                                                    if let MusicLoadState::Failed(msg) = music.load_state.get() {
                                                        return view! {
                                                            <div class="mu-np-error-line" role="status">
                                                                <span class="mu-np-error-text">{msg}</span>
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--xs mu-np-retry-btn"
                                                                    on:click=move |_| music.retry_current()
                                                                >
                                                                    <Icon name=IconName::RefreshCw class="af-icon--xs" />
                                                                    <span>"Retry"</span>
                                                                </button>
                                                            </div>
                                                        }
                                                        .into_any();
                                                    }
                                                    if track_artists_for_row.is_empty() {
                                                        view! {
                                                            <p class="mu-np-artist" title=artist_tooltip_for_row.clone()>
                                                                {artist_display_for_row.clone()}
                                                            </p>
                                                        }.into_any()
                                                    } else {
                                                        let total = track_artists_for_row.len();
                                                        view! {
                                                            <div class="mu-np-artists" title=artist_tooltip_for_row.clone()>
                                                                {track_artists_for_row
                                                                    .clone()
                                                                    .into_iter()
                                                                    .enumerate()
                                                                    .map(|(i, ar)| {
                                                                        let sep = (i + 1 < total).then_some(", ");
                                                                        let name = ar.name;
                                                                        match ar.id {
                                                                            Some(aid) => view! {
                                                                                <span class="mu-np-artist-item">
                                                                                    <button
                                                                                        type="button"
                                                                                        class="mu-np-artist-btn"
                                                                                        on:click=move |_| {
                                                                                            navigate_from_sheet(format!(
                                                                                                "/music/artist/{}",
                                                                                                encode_uri_component(&aid)
                                                                                            ));
                                                                                        }
                                                                                    >
                                                                                        {name}
                                                                                    </button>
                                                                                    {sep.map(|s| view! { <span class="mu-np-artist-sep" aria-hidden="true">{s}</span> })}
                                                                                </span>
                                                                            }.into_any(),
                                                                            None => view! {
                                                                                <span class="mu-np-artist-item">
                                                                                    <span class="mu-np-artist">{name}</span>
                                                                                    {sep.map(|s| view! { <span class="mu-np-artist-sep" aria-hidden="true">{s}</span> })}
                                                                                </span>
                                                                            }.into_any(),
                                                                        }
                                                                    })
                                                                    .collect_view()}
                                                            </div>
                                                        }.into_any()
                                                    }
                                                }
                                            }

                                            {unavailable.then(|| {
                                                let tref = trk_ref_link.clone();
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="mu-np-unavail-link"
                                                        on:click=move |_| {
                                                            navigate_from_sheet(format!(
                                                                "/music/track/{}",
                                                                encode_uri_component(&tref)
                                                            ));
                                                        }
                                                    >
                                                        <Icon name=IconName::TriangleAlert class="af-icon--xs" />
                                                        <span>"Song unavailable · Find replacement"</span>
                                                    </button>
                                                }
                                            })}
                                        </div>

                                        <div class="mu-np-identity-actions">
                                            <button
                                                type="button"
                                                class="mu-np-icon-btn mu-np-fav-btn"
                                                data-active=is_fav.to_string()
                                                aria-pressed=is_fav.to_string()
                                                aria-label=if is_fav { "Remove from Favorites" } else { "Favorite song" }
                                                disabled=move || fav_busy.get()
                                                on:click=move |_| toggle_favorite(trk_fav.clone())
                                            >
                                                <Icon name=IconName::Heart class="af-icon" />
                                            </button>
                                        </div>
                                    </div>

                                    <NowPlayingScrubber music=music disabled=party_controls_locked />

                                    // Primary Apple-Music transport row with Shuffle and Repeat.
                                    <div class="mu-np-transport" role="group" aria-label="Playback controls">
                                        <button
                                            type="button"
                                            class="mu-np-transport-sub-btn"
                                            data-active=move || (!party_controls_locked.get() && is_shuffled.get()).to_string()
                                            aria-pressed=move || (!party_controls_locked.get() && is_shuffled.get()).to_string()
                                            disabled=move || party_controls_locked.get()
                                            aria-label=move || {
                                                if party_controls_locked.get() {
                                                    "Shuffle (host-only room)"
                                                } else if is_shuffled.get() {
                                                    "Turn off shuffle"
                                                } else {
                                                    "Turn on shuffle"
                                                }
                                            }
                                            title=move || {
                                                if party_controls_locked.get() {
                                                    "Only the host can control this room"
                                                } else if is_shuffled.get() {
                                                    "Shuffle: On"
                                                } else {
                                                    "Shuffle: Off"
                                                }
                                            }
                                            on:click=move |_| {
                                                if !party_controls_locked.get_untracked() {
                                                    music.set_shuffle(!is_shuffled.get_untracked());
                                                }
                                            }
                                        >
                                            <Icon name=IconName::Shuffle class="af-icon" />
                                        </button>

                                        <button
                                            type="button"
                                            class="mu-np-transport-btn"
                                            disabled=move || party_controls_locked.get()
                                            aria-label=move || {
                                                if party_controls_locked.get() {
                                                    "Previous track (host-only room)"
                                                } else {
                                                    "Previous track"
                                                }
                                            }
                                            title=move || {
                                                party_controls_locked
                                                    .get()
                                                    .then_some("Only the host can control this room")
                                            }
                                            on:click=move |_| {
                                                if !party_controls_locked.get_untracked() {
                                                    music.prev();
                                                }
                                            }
                                        >
                                            <Icon name=IconName::SkipBack class="mu-icon-solid" />
                                        </button>

                                        <button
                                            type="button"
                                            class="mu-np-play-btn"
                                            aria-busy=move || is_loading_to_play.get().to_string()
                                            disabled=move || waiting_for_host.get()
                                            title=move || waiting_for_host.get().then_some("The host has paused the room")
                                            aria-label=move || {
                                                if waiting_for_host.get() {
                                                    "Play (waiting for the host)"
                                                } else if is_play_engaged.get() {
                                                    if in_party.get() { "Pause on this device" } else { "Pause" }
                                                } else if in_party.get() && music.party_local_hold.get() {
                                                    "Rejoin room playback"
                                                } else {
                                                    "Play"
                                                }
                                            }
                                            on:click=move |_| toggle_play_intent()
                                        >
                                            {move || {
                                                if is_loading_to_play.get() {
                                                    view! { <span class="mh-spinner" aria-hidden="true"></span> }.into_any()
                                                } else if is_play_engaged.get() {
                                                    view! { <Icon name=IconName::Pause class="mu-icon-solid" /> }.into_any()
                                                } else {
                                                    view! { <Icon name=IconName::Play class="mu-icon-solid" /> }.into_any()
                                                }
                                            }}
                                        </button>

                                        <button
                                            type="button"
                                            class="mu-np-transport-btn"
                                            disabled=move || party_controls_locked.get()
                                            aria-label=move || {
                                                if party_controls_locked.get() {
                                                    "Next track (host-only room)"
                                                } else {
                                                    "Next track"
                                                }
                                            }
                                            title=move || {
                                                party_controls_locked
                                                    .get()
                                                    .then_some("Only the host can control this room")
                                            }
                                            on:click=move |_| {
                                                if !party_controls_locked.get_untracked() {
                                                    music.next();
                                                }
                                            }
                                        >
                                            <Icon name=IconName::SkipForward class="mu-icon-solid" />
                                        </button>

                                        <button
                                            type="button"
                                            class="mu-np-transport-sub-btn"
                                            data-active=move || (!party_controls_locked.get() && repeat_mode.get() != MusicRepeatMode::Off).to_string()
                                            aria-pressed=move || (!party_controls_locked.get() && repeat_mode.get() != MusicRepeatMode::Off).to_string()
                                            disabled=move || party_controls_locked.get()
                                            aria-label=move || {
                                                if party_controls_locked.get() {
                                                    "Repeat (host-only room)"
                                                } else {
                                                    match repeat_mode.get() {
                                                        MusicRepeatMode::Off => "Repeat: Off",
                                                        MusicRepeatMode::All => "Repeat: All",
                                                        MusicRepeatMode::One => "Repeat: One",
                                                    }
                                                }
                                            }
                                            title=move || {
                                                if party_controls_locked.get() {
                                                    "Only the host can control this room"
                                                } else {
                                                    match repeat_mode.get() {
                                                        MusicRepeatMode::Off => "Repeat: Off",
                                                        MusicRepeatMode::All => "Repeat: All",
                                                        MusicRepeatMode::One => "Repeat: One",
                                                    }
                                                }
                                            }
                                            on:click=move |_| {
                                                if !party_controls_locked.get_untracked() {
                                                    music.cycle_repeat();
                                                }
                                            }
                                        >
                                            {move || match repeat_mode.get() {
                                                MusicRepeatMode::One => {
                                                    view! { <Icon name=IconName::Repeat1 class="af-icon" /> }.into_any()
                                                }
                                                _ => {
                                                    view! { <Icon name=IconName::Repeat class="af-icon" /> }.into_any()
                                                }
                                            }}
                                        </button>
                                    </div>

                                    // Volume slider (hidden on iPhone/iPad).
                                    <Show when=move || !music.is_apple_mobile>
                                        <NowPlayingVolumeBar music=music />
                                    </Show>

                                    // Bottom utility row: Lyrics / Playback / Listen Together / Queue.
                                    <div class="mu-np-utility-row" role="group" aria-label="Now Playing views">
                                        <button
                                            type="button"
                                            class="mu-np-utility-btn"
                                            data-active=move || music.lyrics_open.get().to_string()
                                            aria-pressed=move || music.lyrics_open.get().to_string()
                                            aria-label="Lyrics"
                                            title="Lyrics"
                                            on:click=move |_| {
                                                let next = !music.lyrics_open.get_untracked();
                                                music.lyrics_open.set(next);
                                                if next {
                                                    music.queue_drawer_open.set(false);
                                                }
                                            }
                                        >
                                            <Icon name=IconName::Quote class="af-icon" />
                                            <span class="mu-np-utility-label">"Lyrics"</span>
                                        </button>

                                        <button
                                            type="button"
                                            class="mu-np-utility-btn"
                                            aria-haspopup="dialog"
                                            aria-label="Playback and audio settings"
                                            title="Playback"
                                            on:click=move |_| music.audio_settings_open.set(true)
                                        >
                                            <Icon name=IconName::SlidersHorizontal class="af-icon" />
                                            <span class="mu-np-utility-label">"Playback"</span>
                                        </button>

                                        <button
                                            type="button"
                                            class="mu-np-utility-btn"
                                            data-active=move || in_party.get().to_string()
                                            aria-label=move || {
                                                if in_party.get() {
                                                    "Open Listen Together room"
                                                } else {
                                                    "Listen Together"
                                                }
                                            }
                                            title="Listen Together"
                                            on:click=move |_| {
                                                navigate_from_sheet("/music/friends".to_string());
                                            }
                                        >
                                            <Icon name=IconName::Users class="af-icon" />
                                            <span class="mu-np-utility-label">"Together"</span>
                                        </button>

                                        <button
                                            type="button"
                                            class="mu-np-utility-btn"
                                            data-active=move || music.queue_drawer_open.get().to_string()
                                            aria-pressed=move || music.queue_drawer_open.get().to_string()
                                            aria-label="Playing Next queue"
                                            title="Playing Next"
                                            on:click=move |_| {
                                                let next = !music.queue_drawer_open.get_untracked();
                                                music.queue_drawer_open.set(next);
                                                if next {
                                                    music.lyrics_open.set(false);
                                                }
                                            }
                                        >
                                            <Icon name=IconName::List class="af-icon" />
                                            <span class="mu-np-utility-label">"Queue"</span>
                                        </button>
                                    </div>
                                </div>
                            }.into_any()
                        }
                    }}

                    // Side / Secondary panel (Lyrics or Queue).
                    <Show when=move || side_panel.get() != ActiveSidePanel::None>
                        <aside class="mu-np-secondary">
                            {move || match side_panel.get() {
                                ActiveSidePanel::Lyrics => view! { <MusicLyricsPanel music=music /> }.into_any(),
                                ActiveSidePanel::Queue => view! {
                                    <MusicQueueDrawer music=music />
                                }.into_any(),
                                ActiveSidePanel::None => ().into_any(),
                            }}
                        </aside>
                    </Show>
                </div>
            </div>
        </Show>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_scrubber_and_remaining_time_math_clamps_cleanly() {
        assert_eq!(progress_fraction(0, 0), 0.0);
        assert!((progress_fraction(90_000, 180_000) - 0.5).abs() < 1e-6);
        assert_eq!(progress_fraction(240_000, 180_000), 1.0);

        assert_eq!(scrub_target_ms(0.25, 200_000), 50_000);
        assert_eq!(scrub_target_ms(-0.5, 200_000), 0);
        assert_eq!(scrub_target_ms(1.5, 200_000), 200_000);
        assert_eq!(scrub_target_ms(f64::NAN, 200_000), 0);

        assert_eq!(format_remaining_ms(44_000, 180_000), "\u{2212}2:16");
        assert_eq!(format_remaining_ms(200_000, 180_000), "\u{2212}0:00");
    }

    #[test]
    fn keyboard_seek_and_volume_controls_cover_all_slider_keys() {
        assert_eq!(
            keyboard_seek_target_ms("ArrowRight", false, 10_000, 60_000),
            Some(15_000)
        );
        assert_eq!(
            keyboard_seek_target_ms("ArrowRight", true, 10_000, 60_000),
            Some(25_000)
        );
        assert_eq!(
            keyboard_seek_target_ms("ArrowLeft", false, 2_000, 60_000),
            Some(0)
        );
        assert_eq!(
            keyboard_seek_target_ms("PageUp", false, 40_000, 60_000),
            Some(60_000)
        );
        assert_eq!(
            keyboard_seek_target_ms("Home", false, 40_000, 60_000),
            Some(0)
        );
        assert_eq!(
            keyboard_seek_target_ms("End", false, 10_000, 60_000),
            Some(60_000)
        );
        assert_eq!(keyboard_seek_target_ms("a", false, 10_000, 60_000), None);

        assert_eq!(keyboard_volume_target("ArrowUp", 0.98), Some(1.0));
        assert_eq!(keyboard_volume_target("ArrowDown", 0.02), Some(0.0));
        assert_eq!(keyboard_volume_target("Home", 0.7), Some(0.0));
        assert_eq!(keyboard_volume_target("End", 0.2), Some(1.0));
    }

    #[test]
    fn swipe_dismiss_and_speed_formatting_behave_predictably() {
        assert!(!should_dismiss_swipe(20.0, 0.2));
        assert!(!should_dismiss_swipe(25.0, 1.2));
        assert!(should_dismiss_swipe(115.0, 0.1));
        assert!(should_dismiss_swipe(50.0, 0.7));

        assert_eq!(format_speed_label(1.0), "1\u{00d7}");
        assert_eq!(format_speed_label(1.5), "1.5\u{00d7}");
        assert_eq!(format_speed_label(1.25), "1.25\u{00d7}");
        assert_eq!(format_speed_label(0.1), "0.5\u{00d7}");
        assert_eq!(format_speed_label(5.0), "2\u{00d7}");
    }
}
