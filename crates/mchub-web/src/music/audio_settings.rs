//! Playback & audio settings sheet: crossfade, gapless, Sound Check, 10-band EQ with presets,
//! playback speed, sleep timer, Autoplay, explicit content filter, add-favourites-to-library,
//! and opt-in listening sharing.
//!
//! Hardware-gated: iPhone/iPad (`music.is_apple_mobile`) hides Web Audio & dual-deck controls
//! (crossfade, gapless, Sound Check, 10-band EQ) so only capabilities the device can actually
//! perform are shown.
//! All preference writes go solely through `music.update_prefs(...)`.

use gloo_timers::callback::Interval;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicPrefs, MUSIC_CROSSFADE_MAX_MS, MUSIC_EQ_BAND_COUNT, MUSIC_EQ_BAND_MAX_TENTHS_DB,
    MUSIC_EQ_BAND_MIN_TENTHS_DB,
};
use wasm_bindgen_futures::spawn_local;

use crate::icons::{Icon, IconName};
use crate::music::components::{
    close_music_sheet_history, navigate_from_music_sheet, open_music_sheet_history,
};
use crate::music::credits::{
    active_html_element, focus_first_in, restore_focus, trap_dialog_focus,
};
use crate::music::now_playing::{
    format_sleep_remaining_ms, format_speed_label, PLAYBACK_SPEED_OPTIONS,
    SLEEP_TIMER_MINUTE_PRESETS,
};
use crate::music::state::{music_ctx, MusicSleepTimer};
use crate::AppContext;

/// Standard 10-band ISO octave center frequency labels.
pub const EQ_BAND_LABELS: [&str; MUSIC_EQ_BAND_COUNT] = [
    "32", "64", "125", "250", "500", "1K", "2K", "4K", "8K", "16K",
];

/// Accessible full frequency descriptions for screen readers.
pub const EQ_BAND_ARIA_LABELS: [&str; MUSIC_EQ_BAND_COUNT] = [
    "32 Hz", "64 Hz", "125 Hz", "250 Hz", "500 Hz", "1 kHz", "2 kHz", "4 kHz", "8 kHz", "16 kHz",
];

/// Definition of one built-in 10-band equalizer preset (tenths of dB per band).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EqPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub bands: [i16; MUSIC_EQ_BAND_COUNT],
}

/// Built-in 10-band graphic EQ presets (values in tenths of dB, `-120..=120`).
pub const EQ_PRESETS: &[EqPreset] = &[
    EqPreset {
        id: "flat",
        label: "Flat",
        bands: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    },
    EqPreset {
        id: "acoustic",
        label: "Acoustic",
        bands: [40, 35, 30, 10, 15, 15, 25, 35, 30, 15],
    },
    EqPreset {
        id: "bass_booster",
        label: "Bass Booster",
        bands: [55, 45, 35, 20, 5, 0, 0, 0, 0, 0],
    },
    EqPreset {
        id: "bass_reducer",
        label: "Bass Reducer",
        bands: [-50, -40, -30, -15, 0, 0, 0, 0, 0, 0],
    },
    EqPreset {
        id: "classical",
        label: "Classical",
        bands: [40, 30, 20, 15, -10, -10, 0, 20, 30, 35],
    },
    EqPreset {
        id: "dance",
        label: "Dance",
        bands: [35, 55, 40, 0, 15, 30, 40, 35, 25, 5],
    },
    EqPreset {
        id: "deep",
        label: "Deep",
        bands: [45, 35, 15, 10, 25, 20, 10, -15, -30, -40],
    },
    EqPreset {
        id: "electronic",
        label: "Electronic",
        bands: [40, 35, 10, 0, -15, 15, 10, 15, 35, 45],
    },
    EqPreset {
        id: "hip_hop",
        label: "Hip-Hop",
        bands: [45, 40, 15, 25, -10, -10, 15, -5, 20, 30],
    },
    EqPreset {
        id: "jazz",
        label: "Jazz",
        bands: [35, 25, 10, 15, -15, -15, 0, 15, 25, 35],
    },
    EqPreset {
        id: "late_night",
        label: "Late Night",
        bands: [25, 15, 10, 5, 15, 15, 10, 5, -15, -25],
    },
    EqPreset {
        id: "loudness",
        label: "Loudness",
        bands: [50, 35, 0, 0, -15, 0, -5, -40, 45, 10],
    },
    EqPreset {
        id: "pop",
        label: "Pop",
        bands: [-15, -10, 0, 15, 35, 35, 15, 0, -10, -15],
    },
    EqPreset {
        id: "r_and_b",
        label: "R&B",
        bands: [25, 55, 45, 10, -20, -10, 20, 25, 25, 30],
    },
    EqPreset {
        id: "rock",
        label: "Rock",
        bands: [45, 35, 25, 10, -5, -10, 5, 20, 30, 40],
    },
    EqPreset {
        id: "small_speakers",
        label: "Small Speakers",
        bands: [50, 40, 30, 20, 10, 0, -10, -20, -30, -40],
    },
    EqPreset {
        id: "spoken_word",
        label: "Spoken Word",
        bands: [-35, -15, 0, 10, 30, 40, 40, 35, 20, 0],
    },
    EqPreset {
        id: "treble_booster",
        label: "Treble Booster",
        bands: [0, 0, 0, 0, 0, 10, 25, 35, 45, 55],
    },
    EqPreset {
        id: "vocal_booster",
        label: "Vocal Booster",
        bands: [-15, -25, -25, 10, 35, 35, 25, 15, 0, -15],
    },
];

/// Looks up built-in preset gains by id.
pub fn preset_bands(preset_id: &str) -> Option<[i16; MUSIC_EQ_BAND_COUNT]> {
    EQ_PRESETS
        .iter()
        .find(|p| p.id == preset_id)
        .map(|p| p.bands)
}

/// Returns the matching preset id for `bands`, or `"custom"` if no preset matches exactly.
pub fn detect_preset_id(bands: &[i16; MUSIC_EQ_BAND_COUNT]) -> &'static str {
    EQ_PRESETS
        .iter()
        .find(|p| &p.bands == bands)
        .map(|p| p.id)
        .unwrap_or("custom")
}

/// Formats an EQ band gain in tenths of dB (e.g. `35` -> `"+3.5 dB"`, `0` -> `"0.0 dB"`).
pub fn format_eq_gain_tenths(tenths_db: i16) -> String {
    let clamped = tenths_db.clamp(MUSIC_EQ_BAND_MIN_TENTHS_DB, MUSIC_EQ_BAND_MAX_TENTHS_DB);
    let whole = clamped / 10;
    let frac = (clamped % 10).abs();
    if clamped > 0 {
        format!("+{whole}.{frac} dB")
    } else if clamped < 0 && whole == 0 {
        format!("-0.{frac} dB")
    } else {
        format!("{whole}.{frac} dB")
    }
}

/// Formats crossfade duration in milliseconds (`0` -> `"Off"`, `4000` -> `"4 s"`).
pub fn format_crossfade_ms(ms: u16) -> String {
    let secs = ms.min(MUSIC_CROSSFADE_MAX_MS) / 1000;
    if secs == 0 {
        "Off".to_string()
    } else {
        format!("{secs} s")
    }
}

/// Handle position of an equalizer slider from 0 to 1, for `--mu-range`.
fn eq_gain_fraction(tenths: i16) -> String {
    let (min, max) = (
        f64::from(MUSIC_EQ_BAND_MIN_TENTHS_DB),
        f64::from(MUSIC_EQ_BAND_MAX_TENTHS_DB),
    );
    let fraction = (f64::from(tenths) - min) / (max - min);
    format!("{:.3}", fraction.clamp(0.0, 1.0))
}

/// Human-readable status badge for an active [`MusicSleepTimer`] at `now_ms`.
pub fn sleep_timer_status_label(timer: MusicSleepTimer, now_ms: u64) -> Option<String> {
    match timer {
        MusicSleepTimer::Off => None,
        MusicSleepTimer::EndOfTrack => Some("End of song".to_string()),
        MusicSleepTimer::EndOfAlbum => Some("End of album".to_string()),
        MusicSleepTimer::UntilEpochMs(target) => {
            let rem = target.saturating_sub(now_ms);
            if rem == 0 {
                Some("Stopping…".to_string())
            } else {
                Some(format_sleep_remaining_ms(rem))
            }
        }
    }
}

/// Clamps and updates a single EQ band, switching `eq_preset` to the matching preset or `"custom"`.
pub fn set_eq_band_in_prefs(prefs: &mut MusicPrefs, band_idx: usize, tenths_db: i16) {
    if band_idx >= MUSIC_EQ_BAND_COUNT {
        return;
    }
    prefs.eq_bands[band_idx] =
        tenths_db.clamp(MUSIC_EQ_BAND_MIN_TENTHS_DB, MUSIC_EQ_BAND_MAX_TENTHS_DB);
    prefs.eq_preset = detect_preset_id(&prefs.eq_bands).to_string();
    prefs.clamp_in_place();
}

/// Applies a named EQ preset to `prefs` (no-op for unknown ids).
pub fn apply_eq_preset_in_prefs(prefs: &mut MusicPrefs, preset_id: &str) {
    if let Some(bands) = preset_bands(preset_id) {
        prefs.eq_preset = preset_id.to_string();
        prefs.eq_bands = bands;
        prefs.clamp_in_place();
    }
}

/// Playback & Audio Settings modal sheet mounted once inside `<MusicPlayerHost/>`
/// and opened via `MusicUiContext::audio_settings_open` (also works with an empty queue).
#[component]
pub fn MusicAudioSettingsSheet() -> impl IntoView {
    let Some(music) = music_ctx() else {
        return ().into_any();
    };
    let app = use_context::<AppContext>();
    let open = music.audio_settings_open;

    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let sheet_history_id = StoredValue::new(None::<u64>);
    let backdrop_pressed = StoredValue::new(false);
    let now_ms = RwSignal::new(js_sys::Date::now() as u64);
    let can_dsp = !music.is_apple_mobile;

    // Live 1s countdown ticker while sheet is open and a timed sleep timer is running.
    let ticker = StoredValue::new_local(None::<Interval>);
    Effect::new(move |_| {
        let should_tick =
            open.get() && matches!(music.sleep_timer.get(), MusicSleepTimer::UntilEpochMs(_));
        if should_tick {
            now_ms.set(js_sys::Date::now() as u64);
            let iv = Interval::new(1_000, move || {
                let _ = now_ms.try_set(js_sys::Date::now() as u64);
            });
            ticker.set_value(Some(iv));
        } else {
            ticker.set_value(None);
        }
    });
    on_cleanup(move || {
        ticker.set_value(None);
        if let Some(id) = sheet_history_id.try_get_value().flatten() {
            let _ = sheet_history_id.try_set_value(None);
            close_music_sheet_history(id);
        }
    });

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            let id = open_music_sheet_history(move |navigating_away| {
                let _ = sheet_history_id.try_set_value(None);
                if navigating_away {
                    let _ = trigger_el.try_set_value(None);
                }
                let _ = open.try_set(false);
            });
            let _ = sheet_history_id.try_set_value(id);
            trigger_el.set_value(active_html_element());
            now_ms.set(js_sys::Date::now() as u64);
            music.ensure_hydrated();
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open.try_get_untracked().unwrap_or(false) {
                    if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                        focus_first_in(el.as_ref());
                    }
                }
            });
        } else if !is_open && prev == Some(true) {
            if let Some(id) = sheet_history_id.try_get_value().flatten() {
                let _ = sheet_history_id.try_set_value(None);
                close_music_sheet_history(id);
            }
            restore_focus(trigger_el);
        }
        is_open
    });

    let close = move || open.set(false);

    let prefs = Memo::new(move |_| music.prefs.with(|e| e.prefs.clone()));
    let prefs_ready = Memo::new(move |_| music.prefs_loaded.get());
    let autoplay = Memo::new(move |_| music.queue.with(|q| q.autoplay));
    let in_party = Memo::new(move |_| music.party.with(Option::is_some));
    // Crossfade plays the next song over the end of this one, so there is no gap to close.
    let crossfade_on = Memo::new(move |_| !in_party.get() && prefs.with(|p| p.crossfade_ms > 0));
    let gapless_on = Memo::new(move |_| prefs.with(|p| p.gapless) && !crossfade_on.get());

    view! {
        <Show when=move || open.get()>
            <div
                class="mu-sheet-backdrop"
                on:pointerdown=move |ev: web_sys::PointerEvent| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev: web_sys::MouseEvent| {
                    if ev.target() == ev.current_target() && backdrop_pressed.get_value() {
                        close();
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mu-sheet-dialog mu-audio-settings-dialog"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-audio-settings-title"
                    tabindex="-1"
                    on:keydown=move |ev: web_sys::KeyboardEvent| {
                        if ev.key() == "Escape" {
                            ev.prevent_default();
                            ev.stop_propagation();
                            close();
                            return;
                        }
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <header class="mu-sheet-header">
                        <h2 id="mu-audio-settings-title" class="mu-sheet-title">"Playback"</h2>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Playback"
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </header>

                    <div class="mu-sheet-body mu-settings-body">
                        <div class="mu-settings-col">
                        <section class="mu-settings-group" aria-labelledby="mu-settings-output-h">
                            <h3 id="mu-settings-output-h" class="mu-settings-group-title">"Listening On"</h3>
                            <div class="mu-settings-row">
                                <div class="mu-settings-copy">
                                    <span class="mu-settings-label">
                                        {if music.is_apple_mobile {
                                            "This Device"
                                        } else {
                                            "This Browser"
                                        }}
                                    </span>
                                    <span class="mu-settings-hint">
                                        {move || {
                                            music.party.with(|p| match p {
                                                Some(room) => format!(
                                                    "Listen Together room {} · {} listening",
                                                    room.code,
                                                    room.participants.len()
                                                ),
                                                None => "Speakers and headphones are chosen in the settings of your device.".to_string(),
                                            })
                                        }}
                                    </span>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| {
                                        if let Some(a) = app {
                                            navigate_from_music_sheet(&a, "/music/friends");
                                        } else {
                                            close();
                                            if music.now_playing_open.get_untracked() {
                                                music.close_now_playing();
                                            }
                                        }
                                    }
                                >
                                    <Icon name=IconName::Users class="af-icon--sm" />
                                    <span>
                                        {move || if in_party.get() { "Open Listen Together" } else { "Listen Together" }}
                                    </span>
                                </button>
                            </div>
                        </section>

                        // Sleep Timer & Playback Speed (device-local; work on all devices).
                        <section class="mu-settings-group" aria-labelledby="mu-settings-timer-h">
                            <div class="mu-settings-group-head">
                                <h3 id="mu-settings-timer-h" class="mu-settings-group-title">"Sleep Timer"</h3>
                                {move || {
                                    sleep_timer_status_label(music.sleep_timer.get(), now_ms.get())
                                        .map(|lbl| view! { <span class="mu-settings-value">{lbl}</span> })
                                }}
                            </div>
                            <div class="mu-settings-chip-grid mu-settings-chip-grid--timer" role="group" aria-label="Sleep timer presets">
                                <button
                                    type="button"
                                    class="mu-settings-chip"
                                    data-active=move || (music.sleep_timer.get() == MusicSleepTimer::Off).to_string()
                                    aria-pressed=move || (music.sleep_timer.get() == MusicSleepTimer::Off).to_string()
                                    on:click=move |_| music.set_sleep_timer(MusicSleepTimer::Off)
                                >
                                    "Off"
                                </button>
                                {SLEEP_TIMER_MINUTE_PRESETS
                                    .iter()
                                    .copied()
                                    .map(|mins| {
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-settings-chip"
                                                on:click=move |_| {
                                                    let target = (js_sys::Date::now() as u64)
                                                        .saturating_add(u64::from(mins) * 60_000);
                                                    now_ms.set(js_sys::Date::now() as u64);
                                                    music.set_sleep_timer(MusicSleepTimer::UntilEpochMs(target));
                                                }
                                            >
                                                {format!("{mins} min")}
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                                <button
                                    type="button"
                                    class="mu-settings-chip"
                                    data-active=move || (music.sleep_timer.get() == MusicSleepTimer::EndOfTrack).to_string()
                                    aria-pressed=move || (music.sleep_timer.get() == MusicSleepTimer::EndOfTrack).to_string()
                                    on:click=move |_| music.set_sleep_timer(MusicSleepTimer::EndOfTrack)
                                >
                                    "End of song"
                                </button>
                                <button
                                    type="button"
                                    class="mu-settings-chip"
                                    data-active=move || (music.sleep_timer.get() == MusicSleepTimer::EndOfAlbum).to_string()
                                    aria-pressed=move || (music.sleep_timer.get() == MusicSleepTimer::EndOfAlbum).to_string()
                                    on:click=move |_| music.set_sleep_timer(MusicSleepTimer::EndOfAlbum)
                                >
                                    "End of album"
                                </button>
                            </div>
                        </section>

                        <section class="mu-settings-group" aria-labelledby="mu-settings-speed-h">
                            <div class="mu-settings-group-head">
                                <h3 id="mu-settings-speed-h" class="mu-settings-group-title">"Playback Speed"</h3>
                                <span class="mu-settings-value">
                                    {move || format_speed_label(music.playback_rate.get())}
                                </span>
                            </div>
                            <Show when=move || in_party.get()>
                                <p class="mu-settings-hint">
                                    "The room sets the speed while you listen together."
                                </p>
                            </Show>
                            <div class="mu-settings-chip-grid mu-settings-chip-grid--speed" role="group" aria-label="Playback speed options">
                                {PLAYBACK_SPEED_OPTIONS
                                    .iter()
                                    .copied()
                                    .map(|rate| {
                                        let label = format_speed_label(rate);
                                        let is_cur = move || (music.playback_rate.get() - rate).abs() < 0.01;
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-settings-chip"
                                                disabled=move || in_party.get()
                                                data-active=move || (!in_party.get() && is_cur()).to_string()
                                                aria-pressed=move || (!in_party.get() && is_cur()).to_string()
                                                on:click=move |_| music.set_playback_rate(rate)
                                            >
                                                {label}
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        </section>

                        <Show when=move || can_dsp>
                            <section class="mu-settings-group" aria-labelledby="mu-settings-eq-h">
                                <div class="mu-settings-group-head">
                                    <div class="mu-settings-copy">
                                        <h3 id="mu-settings-eq-h" class="mu-settings-group-title">"Equalizer"</h3>
                                        <p class="mu-settings-hint">"Adjust bass, voices and treble yourself or with a preset."</p>
                                    </div>
                                    <button
                                        type="button"
                                        role="switch"
                                        class="mh-switch"
                                        class:mh-switch--on=move || prefs.with(|p| p.eq_enabled)
                                        aria-checked=move || prefs.with(|p| p.eq_enabled).to_string()
                                        aria-label="Enable 10-band Equalizer"
                                        disabled=move || !prefs_ready.get()
                                        on:click=move |_| {
                                            music.update_prefs(|p| p.eq_enabled = !p.eq_enabled);
                                        }
                                    >
                                        <span class="mh-switch-thumb" aria-hidden="true"></span>
                                    </button>
                                </div>

                                <div class="mu-eq-body" hidden=move || !prefs.with(|p| p.eq_enabled)>
                                    <div class="mu-eq-preset-row">
                                        <label for="mu-eq-preset-select" class="mu-settings-label">"Preset"</label>
                                        <div class="mu-eq-preset-controls">
                                            <select
                                                id="mu-eq-preset-select"
                                                class="af-v2-select mu-eq-select"
                                                disabled=move || !prefs_ready.get() || !prefs.with(|p| p.eq_enabled)
                                                prop:value=move || prefs.with(|p| p.eq_preset.clone())
                                                on:change=move |ev| {
                                                    let val = event_target_value(&ev);
                                                    music.update_prefs(|p| apply_eq_preset_in_prefs(p, &val));
                                                }
                                            >
                                                {EQ_PRESETS
                                                    .iter()
                                                    .map(|preset| {
                                                        view! {
                                                            <option value=preset.id>{preset.label}</option>
                                                        }
                                                    })
                                                    .collect_view()}
                                                <option value="custom">"Custom"</option>
                                            </select>
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                data-variant="ghost"
                                                disabled=move || {
                                                    !prefs_ready.get()
                                                        || !prefs.with(|p| p.eq_enabled)
                                                        || prefs.with(|p| p.eq_bands == [0; MUSIC_EQ_BAND_COUNT])
                                                }
                                                on:click=move |_| {
                                                    music.update_prefs(|p| apply_eq_preset_in_prefs(p, "flat"));
                                                }
                                            >
                                                "Reset"
                                            </button>
                                        </div>
                                    </div>

                                    <div
                                        class="mu-eq-bands"
                                        data-enabled=move || prefs.with(|p| p.eq_enabled).to_string()
                                        role="group"
                                        aria-label="10-band graphic equalizer"
                                    >
                                        {(0..MUSIC_EQ_BAND_COUNT)
                                            .map(|idx| {
                                                let band_label = EQ_BAND_LABELS[idx];
                                                let band_aria = EQ_BAND_ARIA_LABELS[idx];
                                                view! {
                                                    <div class="mu-eq-band">
                                                        <span class="mu-eq-band-db">
                                                            {move || format_eq_gain_tenths(prefs.with(|p| p.eq_bands[idx]))}
                                                        </span>
                                                        <span
                                                            class="mu-range mu-range--center"
                                                            style:--mu-range=move || eq_gain_fraction(prefs.with(|p| p.eq_bands[idx]))
                                                        >
                                                            <input
                                                                type="range"
                                                                class="mu-eq-slider"
                                                                min=MUSIC_EQ_BAND_MIN_TENTHS_DB.to_string()
                                                                max=MUSIC_EQ_BAND_MAX_TENTHS_DB.to_string()
                                                                step="5"
                                                                aria-label=format!("{band_aria} gain")
                                                                aria-valuetext=move || format_eq_gain_tenths(prefs.with(|p| p.eq_bands[idx]))
                                                                disabled=move || !prefs_ready.get() || !prefs.with(|p| p.eq_enabled)
                                                                prop:value=move || prefs.with(|p| p.eq_bands[idx]).to_string()
                                                                on:input=move |ev| {
                                                                    if let Ok(val) = event_target_value(&ev).parse::<i16>() {
                                                                        music.update_prefs(|p| set_eq_band_in_prefs(p, idx, val));
                                                                    }
                                                                }
                                                            />
                                                        </span>
                                                        <span class="mu-eq-band-hz">{band_label}</span>
                                                    </div>
                                                }
                                            })
                                            .collect_view()}
                                    </div>
                                </div>
                            </section>
                        </Show>
                        </div>
                        <div class="mu-settings-col">
                        <Show when=move || !prefs_ready.get()>
                            <p class="mu-settings-loading" role="status">
                                "Loading your saved playback settings…"
                            </p>
                        </Show>

                        // Device-capable audio processing (hidden on iPhone/iPad).
                        <Show when=move || can_dsp>
                            <section class="mu-settings-group" aria-labelledby="mu-settings-audio-h">
                                <h3 id="mu-settings-audio-h" class="mu-settings-group-title">"Sound"</h3>

                                <div class="mu-settings-row mu-settings-row--stack">
                                    <div class="mu-settings-row-head">
                                        <label for="mu-crossfade-range" class="mu-settings-label">"Crossfade"</label>
                                        <span class="mu-settings-value">
                                            {move || format_crossfade_ms(prefs.with(|p| p.crossfade_ms))}
                                        </span>
                                    </div>
                                    <p class="mu-settings-hint">
                                        {move || {
                                            if in_party.get() {
                                                "Not available in a Listen Together room."
                                            } else {
                                                "The end of a song fades out while the next one starts."
                                            }
                                        }}
                                    </p>
                                    <span
                                        class="mu-range"
                                        style:--mu-range=move || {
                                            let ms = prefs.with(|p| p.crossfade_ms).min(MUSIC_CROSSFADE_MAX_MS);
                                            format!("{:.3}", f64::from(ms) / f64::from(MUSIC_CROSSFADE_MAX_MS))
                                        }
                                    >
                                        <input
                                            id="mu-crossfade-range"
                                            type="range"
                                            class="mu-settings-range"
                                            min="0"
                                            max="12"
                                            step="1"
                                            disabled=move || !prefs_ready.get() || in_party.get()
                                            prop:value=move || (prefs.with(|p| p.crossfade_ms) / 1000).to_string()
                                            aria-valuetext=move || format_crossfade_ms(prefs.with(|p| p.crossfade_ms))
                                            on:input=move |ev| {
                                                if let Ok(secs) = event_target_value(&ev).parse::<u16>() {
                                                    let ms = secs.saturating_mul(1000).min(MUSIC_CROSSFADE_MAX_MS);
                                                    music.update_prefs(|p| p.crossfade_ms = ms);
                                                }
                                            }
                                        />
                                    </span>
                                </div>

                                <div
                                    class="mu-settings-row"
                                >
                                    <div class="mu-settings-copy">
                                        <span class="mu-settings-label">"Gapless Playback"</span>
                                        <span class="mu-settings-hint">
                                            {move || {
                                                if crossfade_on.get() {
                                                    "Crossfade is on and takes its place."
                                                } else {
                                                    "No silence between the songs of an album."
                                                }
                                            }}
                                        </span>
                                    </div>
                                    <button
                                        type="button"
                                        role="switch"
                                        class="mh-switch"
                                        class:mh-switch--on=gapless_on
                                        aria-checked=move || gapless_on.get().to_string()
                                        aria-label="Gapless Playback"
                                        disabled=move || !prefs_ready.get() || crossfade_on.get()
                                        on:click=move |_| {
                                            music.update_prefs(|p| p.gapless = !p.gapless);
                                        }
                                    >
                                        <span class="mh-switch-thumb" aria-hidden="true"></span>
                                    </button>
                                </div>

                                <div class="mu-settings-row">
                                    <div class="mu-settings-copy">
                                        <span class="mu-settings-label">"Sound Check"</span>
                                        <span class="mu-settings-hint">
                                            "Loud and quiet songs play at about the same volume."
                                        </span>
                                    </div>
                                    <button
                                        type="button"
                                        role="switch"
                                        class="mh-switch"
                                        class:mh-switch--on=move || prefs.with(|p| p.sound_check)
                                        aria-checked=move || prefs.with(|p| p.sound_check).to_string()
                                        aria-label="Sound Check"
                                        disabled=move || !prefs_ready.get()
                                        on:click=move |_| {
                                            music.update_prefs(|p| p.sound_check = !p.sound_check);
                                        }
                                    >
                                        <span class="mh-switch-thumb" aria-hidden="true"></span>
                                    </button>
                                </div>
                            </section>
                        </Show>

                        // Universal listening & privacy preferences (all platforms including iOS).
                        <section class="mu-settings-group" aria-labelledby="mu-settings-listening-h">
                            <h3 id="mu-settings-listening-h" class="mu-settings-group-title">"Listening & Privacy"</h3>

                            <div class="mu-settings-row">
                                <div class="mu-settings-copy">
                                    <span class="mu-settings-label">"Autoplay"</span>
                                    <span class="mu-settings-hint">
                                        "Keep playing similar songs when your queue reaches the end."
                                    </span>
                                </div>
                                <button
                                    type="button"
                                    role="switch"
                                    class="mh-switch"
                                    class:mh-switch--on=move || autoplay.get()
                                    aria-checked=move || autoplay.get().to_string()
                                    aria-label="Autoplay similar songs"
                                    on:click=move |_| {
                                        let next = !autoplay.get_untracked();
                                        music.set_autoplay(next);
                                    }
                                >
                                    <span class="mh-switch-thumb" aria-hidden="true"></span>
                                </button>
                            </div>

                            <div class="mu-settings-row">
                                <div class="mu-settings-copy">
                                    <span class="mu-settings-label">"Allow Explicit Content"</span>
                                    <span class="mu-settings-hint">
                                        "Play songs and albums marked Explicit."
                                    </span>
                                </div>
                                <button
                                    type="button"
                                    role="switch"
                                    class="mh-switch"
                                    class:mh-switch--on=move || prefs.with(|p| p.allow_explicit)
                                    aria-checked=move || prefs.with(|p| p.allow_explicit).to_string()
                                    aria-label="Allow Explicit Content"
                                    disabled=move || !prefs_ready.get()
                                    on:click=move |_| {
                                        music.update_prefs(|p| p.allow_explicit = !p.allow_explicit);
                                    }
                                >
                                    <span class="mh-switch-thumb" aria-hidden="true"></span>
                                </button>
                            </div>

                            <div class="mu-settings-row">
                                <div class="mu-settings-copy">
                                    <span class="mu-settings-label">"Add Favorites to Library"</span>
                                    <span class="mu-settings-hint">
                                        "Favoriting a song, album, or artist also adds it to your library."
                                    </span>
                                </div>
                                <button
                                    type="button"
                                    role="switch"
                                    class="mh-switch"
                                    class:mh-switch--on=move || prefs.with(|p| p.add_favorites_to_library)
                                    aria-checked=move || prefs.with(|p| p.add_favorites_to_library).to_string()
                                    aria-label="Add Favorites to Library"
                                    disabled=move || !prefs_ready.get()
                                    on:click=move |_| {
                                        music.update_prefs(|p| {
                                            p.add_favorites_to_library = !p.add_favorites_to_library;
                                        });
                                    }
                                >
                                    <span class="mh-switch-thumb" aria-hidden="true"></span>
                                </button>
                            </div>

                            <div class="mu-settings-row">
                                <div class="mu-settings-copy">
                                    <span class="mu-settings-label">"Share Listening Activity"</span>
                                    <span class="mu-settings-hint">
                                        "People in this household see what you listened to, and your plays count for the Friends Mix."
                                    </span>
                                </div>
                                <button
                                    type="button"
                                    role="switch"
                                    class="mh-switch"
                                    class:mh-switch--on=move || prefs.with(|p| p.share_listening)
                                    aria-checked=move || prefs.with(|p| p.share_listening).to_string()
                                    aria-label="Share Listening Activity"
                                    disabled=move || !prefs_ready.get()
                                    on:click=move |_| {
                                        music.update_prefs(|p| p.share_listening = !p.share_listening);
                                    }
                                >
                                    <span class="mh-switch-thumb" aria-hidden="true"></span>
                                </button>
                            </div>
                        </section>
                        </div>
                    </div>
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
    fn all_eq_presets_stay_within_contract_bounds_and_roundtrip_detection() {
        assert!(EQ_PRESETS.len() >= 15);
        for preset in EQ_PRESETS {
            assert!(!preset.id.is_empty());
            assert!(!preset.label.is_empty());
            for &band in &preset.bands {
                assert!(
                    (MUSIC_EQ_BAND_MIN_TENTHS_DB..=MUSIC_EQ_BAND_MAX_TENTHS_DB).contains(&band),
                    "preset {} band {band} out of range",
                    preset.id
                );
            }
            assert_eq!(preset_bands(preset.id), Some(preset.bands));
            assert_eq!(detect_preset_id(&preset.bands), preset.id);
        }

        // Custom curve detects as "custom".
        assert_eq!(
            detect_preset_id(&[10, 5, -5, 15, 25, 0, -10, 5, 15, -20]),
            "custom"
        );
    }

    #[test]
    fn eq_band_and_preset_mutations_clamp_and_update_preset_name() {
        let mut prefs = MusicPrefs::default();
        apply_eq_preset_in_prefs(&mut prefs, "rock");
        assert_eq!(prefs.eq_preset, "rock");
        assert_eq!(prefs.eq_bands[0], 45);

        // Tweaking a single band switches preset to custom and clamps extreme inputs.
        set_eq_band_in_prefs(&mut prefs, 0, 999);
        assert_eq!(prefs.eq_bands[0], MUSIC_EQ_BAND_MAX_TENTHS_DB);
        assert_eq!(prefs.eq_preset, "custom");

        set_eq_band_in_prefs(&mut prefs, 9, -999);
        assert_eq!(prefs.eq_bands[9], MUSIC_EQ_BAND_MIN_TENTHS_DB);
    }

    #[test]
    fn formats_eq_gain_crossfade_and_sleep_timer_labels_cleanly() {
        assert_eq!(format_eq_gain_tenths(0), "0.0 dB");
        assert_eq!(format_eq_gain_tenths(35), "+3.5 dB");
        assert_eq!(format_eq_gain_tenths(-5), "-0.5 dB");
        assert_eq!(format_eq_gain_tenths(-120), "-12.0 dB");
        assert_eq!(format_eq_gain_tenths(500), "+12.0 dB");

        assert_eq!(format_crossfade_ms(0), "Off");
        assert_eq!(format_crossfade_ms(5_000), "5 s");
        assert_eq!(format_crossfade_ms(20_000), "12 s");

        assert_eq!(sleep_timer_status_label(MusicSleepTimer::Off, 1_000), None);
        assert_eq!(
            sleep_timer_status_label(MusicSleepTimer::EndOfTrack, 1_000).as_deref(),
            Some("End of song")
        );
        assert_eq!(
            sleep_timer_status_label(MusicSleepTimer::EndOfAlbum, 1_000).as_deref(),
            Some("End of album")
        );
        assert_eq!(
            sleep_timer_status_label(MusicSleepTimer::UntilEpochMs(125_000), 5_000).as_deref(),
            Some("2:00")
        );
        assert_eq!(
            sleep_timer_status_label(MusicSleepTimer::UntilEpochMs(5_000), 10_000).as_deref(),
            Some("Stopping…")
        );
    }
}
