//! Persistent `<MusicPlayerHost/>` mounted once as a sibling of `<main>` in `AuthenticatedShell`.
//!
//! Owns the persistent `<audio>` deck(s) (strictly ONE plain `<audio>` on iPhone/iPad;
//! TWO decks elsewhere for equal-power crossfade and gapless handover), connects them to
//! `/js/music-bridge.js`, registers Music's pause hook with [`PlaybackArbiter`], drives
//! reactive audio prefs, sleep-timer ticking, network/unload lifecycle, keyboard shortcuts,
//! remote handoff / still-listening / Listen Together prompts, and renders `<MusicMiniPlayer/>`.

use gloo_events::{EventListener, EventListenerOptions};
use gloo_timers::callback::Interval;
use leptos::ev;
use leptos::prelude::*;
use wasm_bindgen::JsCast;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MusicEscapeTarget {
    None,
    /// `MusicAddToPlaylistSheet` checks its own busy state before closing; never dismiss sheets
    /// underneath it.
    HandledByChildModal,
    MusicShare,
    AudioSettings,
    Credits,
    PartyPlayPrompt,
    QueueDrawer,
    Lyrics,
    NowPlaying,
}

#[allow(clippy::too_many_arguments)]
fn resolve_music_escape_target(
    add_to_playlist_open: bool,
    share_open: bool,
    audio_settings_open: bool,
    credits_open: bool,
    party_prompt_open: bool,
    queue_drawer_open: bool,
    lyrics_open: bool,
    now_playing_open: bool,
) -> MusicEscapeTarget {
    if add_to_playlist_open {
        MusicEscapeTarget::HandledByChildModal
    } else if share_open {
        MusicEscapeTarget::MusicShare
    } else if audio_settings_open {
        MusicEscapeTarget::AudioSettings
    } else if credits_open {
        MusicEscapeTarget::Credits
    } else if party_prompt_open {
        MusicEscapeTarget::PartyPlayPrompt
    } else if queue_drawer_open {
        MusicEscapeTarget::QueueDrawer
    } else if lyrics_open {
        MusicEscapeTarget::Lyrics
    } else if now_playing_open {
        MusicEscapeTarget::NowPlaying
    } else {
        MusicEscapeTarget::None
    }
}

fn allow_escape_over_editable(
    music_modal_open: bool,
    queue_drawer_open: bool,
    lyrics_open: bool,
    now_playing_open: bool,
) -> bool {
    music_modal_open || queue_drawer_open || lyrics_open || now_playing_open
}

fn handle_music_shortcut(
    music: MusicUiContext,
    app: Option<AppContext>,
    tube: Option<TubeUiContext>,
    ev: &web_sys::KeyboardEvent,
) {
    let share_open = app.is_some_and(|a| a.music_share.with_untracked(Option::is_some));
    let audio_settings_open = music.audio_settings_open.get_untracked();
    let credits_open = music.credits_track.with_untracked(Option::is_some);
    let add_to_playlist_open = music.add_to_playlist.with_untracked(Option::is_some);
    let party_prompt_open = music.party_play_prompt.with_untracked(Option::is_some);
    let queue_drawer_open = music.queue_drawer_open.get_untracked();
    let lyrics_open = music.lyrics_open.get_untracked();
    let now_playing_open = music.now_playing_open.get_untracked();
    let music_modal_open =
        share_open || audio_settings_open || credits_open || add_to_playlist_open;

    if music.mode.get_untracked() == MusicPlayerMode::Off && !party_prompt_open && !music_modal_open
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
    let is_escape = key == "Escape";
    if !is_media_key {
        let tube_theater = tube.is_some_and(|t| t.mode.get_untracked() == TubePlayerMode::Theater);
        let escape_over_editable = is_escape
            && allow_escape_over_editable(
                music_modal_open,
                queue_drawer_open,
                lyrics_open,
                now_playing_open,
            );
        if tube_theater
            || event_within(ev, ".mh-tube-host")
            || (!is_escape && music_modal_open)
            || (!escape_over_editable && is_editable_target(ev))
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
            match resolve_music_escape_target(
                add_to_playlist_open,
                share_open,
                audio_settings_open,
                credits_open,
                party_prompt_open,
                queue_drawer_open,
                lyrics_open,
                now_playing_open,
            ) {
                MusicEscapeTarget::None | MusicEscapeTarget::HandledByChildModal => {}
                MusicEscapeTarget::MusicShare => {
                    if let Some(a) = app {
                        a.music_share.set(None);
                    }
                    ev.prevent_default();
                }
                MusicEscapeTarget::AudioSettings => {
                    music.audio_settings_open.set(false);
                    ev.prevent_default();
                }
                MusicEscapeTarget::Credits => {
                    music.credits_track.set(None);
                    ev.prevent_default();
                }
                MusicEscapeTarget::PartyPlayPrompt => {
                    music.dismiss_party_play_prompt();
                    ev.prevent_default();
                }
                MusicEscapeTarget::QueueDrawer => {
                    music.queue_drawer_open.set(false);
                    ev.prevent_default();
                }
                MusicEscapeTarget::Lyrics => {
                    music.lyrics_open.set(false);
                    ev.prevent_default();
                }
                MusicEscapeTarget::NowPlaying => {
                    music.close_now_playing();
                    ev.prevent_default();
                }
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

#[component]
pub fn MusicPlayerHost() -> impl IntoView {
    let music = music_ctx().unwrap_or_else(provide_music_context);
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

    // Hydrate Music prefs & saved queue once the user has Music access; clear cached sidebar
    // state if Music access is revoked on the same shell.
    if let Some(app) = app {
        let side = use_context::<crate::music::library_side::LibrarySide>();
        Effect::new(move |was_allowed: Option<bool>| {
            let allowed = app
                .session
                .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed));
            if allowed {
                music.ensure_hydrated();
            } else if was_allowed == Some(true) {
                if let Some(side) = side {
                    side.clear();
                }
            }
            allowed
        });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_closes_topmost_music_modal_before_now_playing() {
        assert_eq!(
            resolve_music_escape_target(true, true, true, true, true, true, true, true),
            MusicEscapeTarget::HandledByChildModal
        );
        assert_eq!(
            resolve_music_escape_target(false, true, true, true, false, false, false, true),
            MusicEscapeTarget::MusicShare
        );
        assert_eq!(
            resolve_music_escape_target(false, false, true, true, false, false, false, true),
            MusicEscapeTarget::AudioSettings
        );
        assert_eq!(
            resolve_music_escape_target(false, false, false, true, false, false, false, true),
            MusicEscapeTarget::Credits
        );
        assert_eq!(
            resolve_music_escape_target(false, false, false, false, false, true, false, true),
            MusicEscapeTarget::QueueDrawer
        );
        assert_eq!(
            resolve_music_escape_target(false, false, false, false, false, false, false, true),
            MusicEscapeTarget::NowPlaying
        );
        assert_eq!(
            resolve_music_escape_target(false, false, false, false, false, false, false, false),
            MusicEscapeTarget::None
        );
    }

    #[test]
    fn escape_from_editable_field_requires_open_music_modal_or_sheet() {
        assert!(!allow_escape_over_editable(false, false, false, false));
        assert!(allow_escape_over_editable(true, false, false, false));
        assert!(allow_escape_over_editable(false, true, false, false));
        assert!(allow_escape_over_editable(false, false, true, false));
        assert!(allow_escape_over_editable(false, false, false, true));
    }
}
