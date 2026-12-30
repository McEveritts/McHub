//! Persistent `<MusicPlayerHost/>` mounted once as a sibling of `<main>` in `AuthenticatedShell`.
//!
//! Owns the persistent `<audio>` deck(s) (strictly ONE plain `<audio>` on iPhone/iPad;
//! TWO decks elsewhere for equal-power crossfade and gapless handover), connects them to
//! `/js/music-bridge.js`, registers Music's pause hook with [`PlaybackArbiter`], drives
//! reactive audio prefs, sleep-timer ticking, network/unload lifecycle, keyboard shortcuts,
//! remote handoff / still-listening / Listen Together prompts, and renders `<MusicMiniPlayer/>`.

use gloo_events::{EventListener, EventListenerOptions};
use gloo_timers::callback::Interval;
use gloo_timers::future::TimeoutFuture;
use leptos::ev;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::event_within;
use crate::icons::{Icon, IconName};
use crate::music::audio::{self, MusicShortcut};
use crate::music::audio_settings::MusicAudioSettingsSheet;
use crate::music::bridge::{MusicEngineCallbacks, MusicEngineHandle};
use crate::music::components::is_menu_sheet_viewport;
use crate::music::credits::MusicCreditsSheet;
use crate::music::mini_player::MusicMiniPlayer;
use crate::music::now_playing::NowPlayingSheet;
use crate::music::playlist_picker::MusicAddToPlaylistSheet;
use crate::music::share_sheet::MusicShareSheet;
use crate::music::social::PartyReconnect;
use crate::music::state::{
    music_ctx, provide_music_context, MusicPartyPlayPrompt, MusicPlayerMode, MusicSleepTimer,
    MusicUiContext,
};
use crate::playback_arbiter::{playback_arbiter, PauseHookGuard, PlayerSource};
use crate::tube::state::{tube_ctx, TubePlayerMode, TubeUiContext};
use crate::AppContext;

fn is_editable_target(ev: &web_sys::KeyboardEvent) -> bool {
    let Some(target) = ev.target() else {
        return false;
    };
    let Ok(el) = target.dyn_into::<web_sys::Element>() else {
        return false;
    };
    let tag = el.tag_name().to_ascii_uppercase();
    if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT") {
        // Range inputs are handled separately as sliders; text inputs are editable.
        if tag == "INPUT" {
            let input_type = el
                .get_attribute("type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            if matches!(
                input_type.as_str(),
                "range" | "button" | "checkbox" | "radio"
            ) {
                return false;
            }
        }
        return true;
    }
    el.get_attribute("contenteditable")
        .is_some_and(|v| v.is_empty() || v.eq_ignore_ascii_case("true"))
        || el
            .closest("[contenteditable='true'], [contenteditable='']")
            .ok()
            .flatten()
            .is_some()
}

fn is_slider_target(ev: &web_sys::KeyboardEvent) -> bool {
    let Some(el) = ev
        .target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
    else {
        return false;
    };
    if el.get_attribute("role").as_deref() == Some("slider") {
        return true;
    }
    el.tag_name().eq_ignore_ascii_case("input")
        && el
            .get_attribute("type")
            .is_some_and(|t| t.eq_ignore_ascii_case("range"))
}

fn is_activatable_target(ev: &web_sys::KeyboardEvent) -> bool {
    let Some(el) = ev
        .target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
    else {
        return false;
    };
    let tag = el.tag_name().to_ascii_uppercase();
    if matches!(tag.as_str(), "BUTTON" | "A" | "SUMMARY") {
        return true;
    }
    matches!(
        el.get_attribute("role").as_deref(),
        Some("button" | "link" | "menuitem" | "tab" | "switch" | "checkbox")
    )
}

fn any_foreign_modal_open() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| {
            d.query_selector(
                "dialog[open], .mh-modal-backdrop, .af-v2-modal-backdrop, .mh-cmd-backdrop",
            )
            .ok()
            .flatten()
        })
        .is_some()
}

fn handle_music_shortcut(
    music: MusicUiContext,
    app: Option<AppContext>,
    tube: Option<TubeUiContext>,
    ev: &web_sys::KeyboardEvent,
) {
    if music.mode.get_untracked() == MusicPlayerMode::Off
        && music.party_play_prompt.with_untracked(Option::is_none)
        && music.credits_track.with_untracked(Option::is_none)
    {
        return;
    }
    if ev.default_prevented()
        || ev.ctrl_key()
        || ev.meta_key()
        || ev.alt_key()
        || ev.is_composing()
        || any_foreign_modal_open()
    {
        return;
    }
    // Never steal keyboard shortcuts from Jellyfin immersive player or YouTube Theater / focused Tube.
    if app.is_some_and(|a| a.route.get_untracked().is_immersive()) {
        return;
    }
    let key = ev.key();
    let is_media_key = audio::is_media_shortcut_key(&key);
    if !is_media_key {
        let tube_theater = tube.is_some_and(|t| t.mode.get_untracked() == TubePlayerMode::Theater);
        if tube_theater
            || event_within(ev, ".mh-tube-host")
            || music.credits_track.with_untracked(Option::is_some)
            || music.add_to_playlist.with_untracked(Option::is_some)
            || is_editable_target(ev)
        {
            return;
        }
    }

    // Letter and number shortcuts work on Music pages and in the player only.
    // Elsewhere in McHub, only hardware media keys (and Escape for open Music overlays) apply.
    let in_full = music.mode.get_untracked() == MusicPlayerMode::Full;
    let on_music_route = app.is_some_and(|a| a.route.get_untracked() == crate::Route::Music);
    let inside_host = event_within(ev, ".mu-host");
    let extended_scope = in_full || on_music_route || inside_host;

    if is_media_key {
        let other_player_active = playback_arbiter()
            .active_owner()
            .is_some_and(|owner| owner != PlayerSource::Music);
        if other_player_active && !extended_scope {
            return;
        }
    }

    let Some(shortcut) = audio::music_shortcut_for(&key, ev.shift_key(), extended_scope) else {
        return;
    };

    if key == " " && is_activatable_target(ev) {
        return;
    }
    if is_slider_target(ev)
        && matches!(
            shortcut,
            MusicShortcut::SeekByMs(_) | MusicShortcut::VolumeDelta(_)
        )
    {
        return;
    }
    if ev.repeat()
        && !matches!(
            shortcut,
            MusicShortcut::SeekByMs(_) | MusicShortcut::VolumeDelta(_)
        )
    {
        return;
    }

    match shortcut {
        MusicShortcut::Escape => {
            if music.party_play_prompt.with_untracked(Option::is_some) {
                music.dismiss_party_play_prompt();
                ev.prevent_default();
            } else if music.credits_track.with_untracked(Option::is_some) {
                music.credits_track.set(None);
                ev.prevent_default();
            } else if music.queue_drawer_open.get_untracked() {
                music.queue_drawer_open.set(false);
                ev.prevent_default();
            } else if music.lyrics_open.get_untracked() {
                music.lyrics_open.set(false);
                ev.prevent_default();
            } else if music.now_playing_open.get_untracked() {
                music.close_now_playing();
                ev.prevent_default();
            }
        }
        MusicShortcut::TogglePlay => {
            music.toggle();
            ev.prevent_default();
        }
        MusicShortcut::Pause => {
            music.pause();
            ev.prevent_default();
        }
        MusicShortcut::SeekByMs(delta) => {
            music.seek_by_ms(delta);
            ev.prevent_default();
        }
        MusicShortcut::NextTrack => {
            music.next();
            ev.prevent_default();
        }
        MusicShortcut::PrevTrack => {
            music.prev();
            ev.prevent_default();
        }
        MusicShortcut::ToggleMute => {
            if !music.is_apple_mobile {
                music.toggle_mute();
                ev.prevent_default();
            }
        }
        MusicShortcut::VolumeDelta(delta) => {
            if !music.is_apple_mobile && (in_full || inside_host) {
                let next = (music.volume.get_untracked() + delta).clamp(0.0, 1.0);
                music.set_volume(next);
                ev.prevent_default();
            }
        }
        MusicShortcut::Slower => {
            music.step_playback_rate(false);
            ev.prevent_default();
        }
        MusicShortcut::Faster => {
            music.step_playback_rate(true);
            ev.prevent_default();
        }
        MusicShortcut::ToggleShuffle => {
            let cur = music.queue.with_untracked(|q| q.shuffle);
            music.set_shuffle(!cur);
            ev.prevent_default();
        }
        MusicShortcut::CycleRepeat => {
            music.cycle_repeat();
            ev.prevent_default();
        }
        MusicShortcut::SeekPercent(digit) => {
            let dur = music.duration_ms.get_untracked();
            if dur > 0 {
                let target = (dur as f64 * (f64::from(digit) / 10.0)).round() as u64;
                music.seek_ms(target);
                ev.prevent_default();
            }
        }
    }
}

/// Appends the split Music stylesheet (`<meta name="mchub-music-css">`) once when Music is first
/// needed (direct `/music*` loads already inject it synchronously in the boot script).
pub(crate) fn ensure_music_stylesheet() {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        if doc
            .query_selector("link[data-mchub-music-css]")
            .ok()
            .flatten()
            .is_some()
        {
            return;
        }
        let Some(meta) = doc
            .query_selector(r#"meta[name="mchub-music-css"]"#)
            .ok()
            .flatten()
        else {
            return;
        };
        let Some(href) = meta.get_attribute("content").filter(|s| !s.is_empty()) else {
            return;
        };
        let Ok(link) = doc.create_element("link") else {
            return;
        };
        let _ = link.set_attribute("rel", "stylesheet");
        let _ = link.set_attribute("href", &href);
        let _ = link.set_attribute("crossorigin", "anonymous");
        let _ = link.set_attribute("data-mchub-music-css", "1");
        if let Some(sri) = meta
            .get_attribute("data-integrity")
            .filter(|s| !s.is_empty())
        {
            let _ = link.set_attribute("integrity", &sri);
        }
        if let Some(head) = doc.head() {
            let _ = head.append_child(&link);
        }
    }
}

/// Lightweight startup gate for `<MusicPlayerHostActive/>`.
///
/// People who have Music disabled never mount audio decks, listeners, sheets, or fetch Music CSS.
/// People with Music enabled who open a non-Music page (e.g. `/`) skip Music DOM/engine setup and
/// defer saved-queue hydration until after the initial page has rendered; entering `/music*` or
/// starting playback activates the full host immediately.
#[component]
pub fn MusicPlayerHost() -> impl IntoView {
    let music = music_ctx().unwrap_or_else(provide_music_context);
    let app = use_context::<AppContext>();

    let music_allowed = Memo::new(move |_| {
        app.is_none_or(|a| {
            a.session
                .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
        })
    });

    let needs_host = Memo::new(move |_| {
        if !music_allowed.get() {
            return false;
        }
        let on_music_route = app.is_some_and(|a| a.route.get() == crate::Route::Music);
        let has_share = app.is_some_and(|a| a.music_share.with(Option::is_some));
        on_music_route
            || has_share
            || music.mode.get() != MusicPlayerMode::Off
            || music.now_playing_open.get()
            || music.credits_track.with(Option::is_some)
            || music.add_to_playlist.with(Option::is_some)
            || music.audio_settings_open.get()
            || music.remote_handoff.with(Option::is_some)
            || music.party.with(Option::is_some)
            || music.party_play_prompt.with(Option::is_some)
    });

    let activated = RwSignal::new(false);
    Effect::new(move |_| {
        if !music_allowed.get() {
            activated.set(false);
        } else if needs_host.get() {
            ensure_music_stylesheet();
            if !activated.get_untracked() {
                activated.set(true);
            }
        }
    });

    // Hydrate Music prefs & saved queue immediately when Music is active, or defer until after the
    // initial non-Music page has rendered so Music requests never contend with startup.
    let deferred_scheduled = StoredValue::new(false);
    if let Some(app) = app {
        Effect::new(move |_| {
            if !music_allowed.get() {
                let _ = deferred_scheduled.try_set_value(false);
                return;
            }
            if activated.get() {
                music.ensure_hydrated();
                return;
            }
            if !deferred_scheduled.try_get_value().unwrap_or(false) {
                let _ = deferred_scheduled.try_set_value(true);
                spawn_local(async move {
                    TimeoutFuture::new(4_000).await;
                    let still_allowed = app
                        .session
                        .try_with_untracked(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
                        .unwrap_or(false);
                    if still_allowed {
                        music.ensure_hydrated();
                    }
                });
            }
        });
    }

    view! {
        <Show when=move || music_allowed.get() && activated.get()>
            <MusicPlayerHostActive music=music />
        </Show>
    }
}

#[component]
fn MusicPlayerHostActive(music: MusicUiContext) -> impl IntoView {
    let app = use_context::<AppContext>();
    let is_ios = music.is_apple_mobile;

    let deck_a_ref = NodeRef::<leptos::html::Audio>::new();
    let deck_b_ref = NodeRef::<leptos::html::Audio>::new();
    let engine_handle = StoredValue::new_local(None::<MusicEngineHandle>);
    let window_listeners = StoredValue::new_local(Vec::<EventListener>::new());
    let arbiter_guard = StoredValue::new_local(None::<PauseHookGuard>);
    let sleep_interval = StoredValue::new_local(None::<Interval>);

    // Register Music's arbiter pause hook for the host's lifetime.
    {
        let guard = playback_arbiter().register(PlayerSource::Music, move || {
            music.pause_from_arbiter();
        });
        arbiter_guard.set_value(Some(guard));
    }

    // Catch up on changes made elsewhere while the live connection was down.
    if let Some(app) = app {
        Effect::new(move |previous: Option<u64>| {
            let epoch = app.resync_epoch.get();
            let allowed = app
                .session
                .with_untracked(|s| s.as_ref().is_some_and(|sess| sess.music.allowed));
            if allowed && previous.is_some_and(|last| last != epoch) {
                music.resync_after_reconnect();
            }
            epoch
        });
    }

    // Mount the JS audio engine once the persistent `<audio>` deck(s) are in the DOM.
    Effect::new(move |mounted: Option<bool>| {
        if mounted == Some(true) {
            return true;
        }
        let Some(deck_a) = deck_a_ref.get() else {
            return false;
        };
        let deck_b = if is_ios { None } else { deck_b_ref.get() };
        if !is_ios && deck_b.is_none() {
            return false;
        }
        let handle = MusicEngineHandle::mount(
            &deck_a,
            deck_b.as_ref(),
            MusicEngineCallbacks {
                on_play: Box::new(move |eid| music.on_engine_play(eid)),
                on_playing: Box::new(move |eid| music.on_engine_playing(eid)),
                on_pause: Box::new(move |eid, external| music.on_engine_pause(eid, external)),
                on_waiting: Box::new(move |eid| music.on_engine_waiting(eid)),
                on_time_update: Box::new(move |eid, cur, dur| {
                    music.on_engine_time_update(eid, cur, dur)
                }),
                on_ended: Box::new(move |eid| music.on_engine_ended(eid)),
                on_error: Box::new(move |eid, code, detail| {
                    music.on_engine_error(eid, code, detail)
                }),
                on_autoplay_blocked: Box::new(move |eid| music.on_engine_autoplay_blocked(eid)),
                on_deck_transition: Box::new(move |eid, tref, kind| {
                    music.on_engine_deck_transition(eid, tref, kind)
                }),
                on_wake_from_sleep: Box::new(move |jumped| music.on_engine_wake_from_sleep(jumped)),
            },
        );
        engine_handle.set_value(Some(handle));
        music.sync_engine_audio_prefs();
        true
    });

    // Keep the JS audio engine synchronized reactively whenever prefs or party state change
    Effect::new(move |_| {
        music.prefs.track();
        music.party.track();
        music.sync_engine_audio_prefs();
    });

    // Drive timed sleep countdown only while `MusicSleepTimer::UntilEpochMs` is active.
    Effect::new(move |_| {
        let timer = music.sleep_timer.get();
        if matches!(timer, MusicSleepTimer::UntilEpochMs(_)) {
            music.tick_sleep_timer();
            let iv = Interval::new(1_000, move || {
                music.tick_sleep_timer();
            });
            sleep_interval.set_value(Some(iv));
        } else {
            sleep_interval.set_value(None);
        }
    });

    // Window & document lifecycle listeners (online/offline, pagehide/visibilitychange flush).
    if let Some(window) = web_sys::window() {
        let mut listeners = vec![
            EventListener::new(&window, "online", move |_| music.on_network_online()),
            EventListener::new(&window, "offline", move |_| music.on_network_offline()),
            EventListener::new(&window, "pagehide", move |_| music.flush_unload()),
        ];
        if let Some(doc) = window.document() {
            // Row menus are placed against the window, so they close when their row moves away. On
            // phones and tablets the menu is a sheet of its own: neither the end of a scroll nor the
            // address bar sliding away (a resize) may close it.
            let close_row_menu = move |ev: &web_sys::Event| {
                if !is_menu_sheet_viewport()
                    && music
                        .open_track_menu
                        .try_with_untracked(Option::is_some)
                        .unwrap_or(false)
                    && !event_within(ev, ".mu-track-menu")
                {
                    let _ = music.open_track_menu.try_set(None);
                }
            };
            listeners.push(EventListener::new(&window, "resize", close_row_menu));
            listeners.push(EventListener::new_with_options(
                &doc,
                "scroll",
                EventListenerOptions::run_in_capture_phase(),
                close_row_menu,
            ));
            let doc_clone = doc.clone();
            listeners.push(EventListener::new(&doc, "visibilitychange", move |_| {
                if doc_clone.visibility_state() == web_sys::VisibilityState::Hidden {
                    music.flush_hidden();
                }
            }));
        }
        window_listeners.set_value(listeners);
    }

    // Global Music keyboard shortcuts consistent with McHub.
    let tube = tube_ctx();
    let key_handle = window_event_listener(ev::keydown, move |ev| {
        handle_music_shortcut(music, app, tube, &ev);
    });

    on_cleanup(move || {
        key_handle.remove();
        window_listeners.set_value(Vec::new());
        sleep_interval.set_value(None);
        arbiter_guard.set_value(None);
        music.flush_unload();
        engine_handle.set_value(None);
        music.close_player();
    });

    let music_allowed = Memo::new(move |_| {
        app.is_none_or(|a| {
            a.session
                .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
        })
    });

    let mini_visible = Memo::new(move |_| {
        let immersive = app.is_some_and(|a| a.route.get().is_immersive());
        music_allowed.get() && !immersive && music.mode.get() == MusicPlayerMode::Mini
    });

    let banners_visible = Memo::new(move |_| {
        let immersive = app.is_some_and(|a| a.route.get().is_immersive());
        music_allowed.get() && !immersive
    });

    view! {
        <div
            class="mu-host"
            data-mode=move || match music.mode.get() {
                MusicPlayerMode::Off => "off",
                MusicPlayerMode::Mini => "mini",
                MusicPlayerMode::Full => "full",
            }
            data-playing=move || music.playing.get().to_string()
            data-wants-to-play=move || music.wants_to_play.get().to_string()
            data-queue-ended=move || music.queue_ended.get().to_string()
            data-ios=is_ios.to_string()
            data-metrics=move || music.engine_metrics.get()
        >
            // Strictly ONE plain `<audio>` element on iPhone/iPad; TWO decks elsewhere.
            <audio
                node_ref=deck_a_ref
                class="mu-audio-host"
                preload="auto"
                aria-hidden="true"
            ></audio>
            {(!is_ios).then(|| view! {
                <audio
                    node_ref=deck_b_ref
                    class="mu-audio-host"
                    preload="auto"
                    aria-hidden="true"
                ></audio>
            })}

            // Remote device "Continue here" handoff bar (never auto-plays).
            <Show when=move || banners_visible.get() && music.remote_handoff.with(Option::is_some)>
                {move || {
                    music.remote_handoff.get().map(|handoff| {
                        let device = if handoff.device_label.trim().is_empty() {
                            "Another device".to_string()
                        } else {
                            handoff.device_label
                        };
                        view! {
                            <div class="mu-handoff-banner" role="status" aria-live="polite">
                                <span class="mu-handoff-copy">
                                    <Icon name=IconName::Headphones class="af-icon--sm" />
                                    <span>
                                        <strong>{device}</strong>
                                        " · "
                                        {handoff.summary}
                                    </span>
                                </span>
                                <div class="mu-handoff-actions">
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                                        on:click=move |_| music.accept_remote_handoff()
                                    >
                                        "Continue here"
                                    </button>
                                    <button
                                        type="button"
                                        class="af-v2-icon-btn af-v2-icon-btn--sm"
                                        data-variant="ghost"
                                        aria-label="Dismiss continue listening offer"
                                        on:click=move |_| music.dismiss_remote_handoff()
                                    >
                                        <Icon name=IconName::X class="af-icon--sm" />
                                    </button>
                                </div>
                            </div>
                        }
                    })
                }}
            </Show>

            // 4-hour uninterrupted autoplay guard ("Still listening?").
            <Show when=move || banners_visible.get() && music.still_listening.get()>
                <div class="mu-still-listening-banner" role="alertdialog" aria-label="Still listening?">
                    <span class="mu-still-listening-copy">
                        <Icon name=IconName::Music class="af-icon--sm" />
                        <span>"Still listening? Autoplay paused after 4 hours."</span>
                    </span>
                    <div class="mu-still-listening-actions">
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                            on:click=move |_| music.confirm_still_listening()
                        >
                            "Continue playing"
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            on:click=move |_| music.dismiss_still_listening()
                        >
                            "Stop"
                        </button>
                    </div>
                </div>
            </Show>

            // Listen Together confirmation prompt when starting new playback while in a room.
            <Show when=move || banners_visible.get() && music.party_play_prompt.with(Option::is_some)>
                {move || {
                    music.party_play_prompt.get().map(|prompt| {
                        let can_add = matches!(prompt, MusicPartyPlayPrompt::PlayNow { .. });
                        let label = match prompt {
                            MusicPartyPlayPrompt::PlayNow { label, .. }
                            | MusicPartyPlayPrompt::StartStation { label, .. } => label,
                        };
                        view! {
                            <div class="mu-party-prompt-banner" role="alertdialog" aria-label="Listen Together active">
                                <span class="mu-still-listening-copy">
                                    <Icon name=IconName::Users class="af-icon--sm" />
                                    <span>{format!("You are in Listen Together. Play \"{label}\"?")}</span>
                                </span>
                                <div class="mu-still-listening-actions">
                                    {can_add.then(|| view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| music.resolve_party_play_add_to_room()
                                        >
                                            "Add to room's queue"
                                        </button>
                                    })}
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                                        on:click=move |_| music.resolve_party_play_leave()
                                    >
                                        "Leave and play"
                                    </button>
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        on:click=move |_| music.dismiss_party_play_prompt()
                                    >
                                        "Cancel"
                                    </button>
                                </div>
                            </div>
                        }
                    })
                }}
            </Show>

            <Show when=move || mini_visible.get()>
                <MusicMiniPlayer music=music />
            </Show>

            // Full-screen Now Playing sheet (z-index 92), Song Credits sheet,
            // and Listen Together reconnect watchdog.
            <NowPlayingSheet />
            <MusicCreditsSheet />
            <MusicAddToPlaylistSheet />
            <MusicShareSheet />
            <MusicAudioSettingsSheet />
            <PartyReconnect />
        </div>
    }
}
