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

/// Maximum wait before revealing Music UI if the split stylesheet is slow or fails to load.
#[cfg(target_arch = "wasm32")]
const MUSIC_CSS_FALLBACK_MS: u32 = 1_500;

/// Tracks the load lifecycle of the lazily split Music stylesheet (`mchub-music-*.css`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MusicCssStatus {
    Idle,
    Loading,
    Loaded,
    Failed,
}

impl MusicCssStatus {
    /// Whether a new `<link rel="stylesheet">` request should be started.
    fn should_start_load(self) -> bool {
        matches!(self, Self::Idle | Self::Failed)
    }

    fn on_load(self) -> Self {
        let _ = self;
        Self::Loaded
    }

    fn on_error(self) -> Self {
        match self {
            Self::Loaded => Self::Loaded,
            Self::Idle | Self::Loading | Self::Failed => Self::Failed,
        }
    }
}

/// Shared reactive state for the lazily loaded Music stylesheet, provided in `AuthenticatedShell`
/// so both `<MusicPlayerHost/>` and `<MusicPage/>` avoid unstyled flashes (FOUC) and retry after
/// transient load errors.
#[derive(Clone, Copy)]
pub(crate) struct MusicStylesheetState {
    status: RwSignal<MusicCssStatus>,
    /// True once the stylesheet has loaded (or the fallback timer expired so Music never hangs).
    reveal: RwSignal<bool>,
    #[cfg(target_arch = "wasm32")]
    listeners: StoredValue<Vec<EventListener>, LocalStorage>,
    #[cfg(target_arch = "wasm32")]
    attempt: StoredValue<u64>,
}

impl MusicStylesheetState {
    fn new() -> Self {
        Self {
            status: RwSignal::new(MusicCssStatus::Idle),
            reveal: RwSignal::new(false),
            #[cfg(target_arch = "wasm32")]
            listeners: StoredValue::new_local(Vec::new()),
            #[cfg(target_arch = "wasm32")]
            attempt: StoredValue::new(0),
        }
    }

    fn mark_loaded(&self) {
        let _ = self.status.try_update(|s| *s = s.on_load());
        let _ = self.reveal.try_set(true);
        #[cfg(target_arch = "wasm32")]
        let _ = self.listeners.try_set_value(Vec::new());
    }

    fn mark_failed(&self) {
        let _ = self.status.try_update(|s| *s = s.on_error());
        #[cfg(target_arch = "wasm32")]
        let _ = self.listeners.try_set_value(Vec::new());
    }

    fn is_ready(&self) -> bool {
        self.reveal.get() || self.status.get() == MusicCssStatus::Loaded
    }
}

/// Provides [`MusicStylesheetState`] once in the signed-in shell.
pub(crate) fn provide_music_stylesheet_state() {
    if use_context::<MusicStylesheetState>().is_none() {
        provide_context(MusicStylesheetState::new());
    }
}

/// Whether the lazily loaded Music stylesheet is ready (or its fallback wait expired).
pub(crate) fn music_stylesheet_ready() -> bool {
    use_context::<MusicStylesheetState>().is_none_or(|state| state.is_ready())
}

/// Appends a low-priority `<link rel="prefetch" as="style">` for the split Music stylesheet once
/// the initial non-Music page is idle, warming browser/SW cache before the user opens Music.
pub(crate) fn prefetch_music_stylesheet() {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        if doc
            .query_selector("link[data-mchub-music-css], link[data-mchub-music-css-prefetch]")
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
        let _ = link.set_attribute("rel", "prefetch");
        let _ = link.set_attribute("as", "style");
        let _ = link.set_attribute("href", &href);
        let _ = link.set_attribute("crossorigin", "anonymous");
        let _ = link.set_attribute("data-mchub-music-css-prefetch", "1");
        if let Some(head) = doc.head() {
            let _ = head.append_child(&link);
        }
    }
}

/// Ensures the split Music stylesheet (`<meta name="mchub-music-css">`) is loaded and updates
/// [`MusicStylesheetState`]. On load error, removes the failed `<link>` so a later navigation or
/// activation retries automatically; a bounded fallback timer prevents Music UI from hanging.
pub(crate) fn ensure_music_stylesheet() {
    let state = use_context::<MusicStylesheetState>();
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Some(state) = state {
            state.mark_loaded();
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            if let Some(state) = state {
                state.mark_loaded();
            }
            return;
        };
        let Some(meta) = doc
            .query_selector(r#"meta[name="mchub-music-css"]"#)
            .ok()
            .flatten()
        else {
            // Unsplit build or tests without a split stylesheet meta tag.
            if let Some(state) = state {
                state.mark_loaded();
            }
            return;
        };
        let Some(href) = meta.get_attribute("content").filter(|s| !s.is_empty()) else {
            if let Some(state) = state {
                state.mark_loaded();
            }
            return;
        };

        let is_link_loaded = |el: &web_sys::Element| -> bool {
            if el.get_attribute("data-mchub-music-css").as_deref() == Some("loaded") {
                return true;
            }
            js_sys::Reflect::get(el.as_ref(), &wasm_bindgen::JsValue::from_str("sheet"))
                .ok()
                .is_some_and(|v| !v.is_null() && !v.is_undefined())
        };

        let existing = doc
            .query_selector("link[data-mchub-music-css]")
            .ok()
            .flatten();
        if let Some(el) = existing.as_ref() {
            if is_link_loaded(el) {
                let _ = el.set_attribute("data-mchub-music-css", "loaded");
                if let Some(state) = state {
                    state.mark_loaded();
                }
                return;
            }
        }

        if let Some(state) = state {
            if state.status.get_untracked() == MusicCssStatus::Loading && existing.is_some() {
                return;
            }
            if !state.status.get_untracked().should_start_load() && existing.is_some() {
                return;
            }
            let _ = state.status.try_set(MusicCssStatus::Loading);
        }

        let (link, needs_append) = match existing {
            Some(el) => (el, false),
            None => {
                let Ok(el) = doc.create_element("link") else {
                    if let Some(state) = state {
                        state.mark_loaded();
                    }
                    return;
                };
                let _ = el.set_attribute("rel", "stylesheet");
                let _ = el.set_attribute("href", &href);
                let _ = el.set_attribute("crossorigin", "anonymous");
                let _ = el.set_attribute("data-mchub-music-css", "loading");
                if let Some(sri) = meta
                    .get_attribute("data-integrity")
                    .filter(|s| !s.is_empty())
                {
                    let _ = el.set_attribute("integrity", &sri);
                }
                (el, true)
            }
        };

        let head = if needs_append {
            let Some(head) = doc.head() else {
                if let Some(state) = state {
                    state.mark_loaded();
                }
                return;
            };
            Some(head)
        } else {
            None
        };

        if let Some(state) = state {
            let link_on_load = link.clone();
            let on_load = EventListener::once(&link, "load", move |_| {
                let _ = link_on_load.set_attribute("data-mchub-music-css", "loaded");
                state.mark_loaded();
            });
            let link_on_err = link.clone();
            let on_err = EventListener::once(&link, "error", move |_| {
                link_on_err.remove();
                state.mark_failed();
            });
            let _ = state.listeners.try_set_value(vec![on_load, on_err]);

            let next_attempt = state
                .attempt
                .try_update_value(|n| {
                    *n = n.wrapping_add(1);
                    *n
                })
                .unwrap_or(1);
            spawn_local(async move {
                TimeoutFuture::new(MUSIC_CSS_FALLBACK_MS).await;
                if state.attempt.try_get_value() == Some(next_attempt)
                    && !state.reveal.try_get_untracked().unwrap_or(true)
                {
                    // Reveal Music UI even if CSS stalled/failed so the page never hangs;
                    // `status` stays Loading/Failed so a later navigation can still retry.
                    let _ = state.reveal.try_set(true);
                }
            });
        }

        if let Some(head) = head {
            let _ = head.append_child(&link);
        }
    }
}

fn should_clear_music_sidebar_on_change(was_allowed: Option<bool>, allowed: bool) -> bool {
    !allowed && was_allowed == Some(true)
}

#[allow(clippy::too_many_arguments)]
fn should_activate_music_ui(
    music_allowed: bool,
    on_music_route: bool,
    has_share: bool,
    mode: MusicPlayerMode,
    wants_to_play: bool,
    now_playing_open: bool,
    credits_open: bool,
    add_to_playlist_open: bool,
    audio_settings_open: bool,
    remote_handoff_open: bool,
    party_open: bool,
    party_prompt_open: bool,
) -> bool {
    music_allowed
        && (on_music_route
            || has_share
            || mode != MusicPlayerMode::Off
            || wants_to_play
            || now_playing_open
            || credits_open
            || add_to_playlist_open
            || audio_settings_open
            || remote_handoff_open
            || party_open
            || party_prompt_open)
}

/// Persistent Music host mounted once in `AuthenticatedShell`.
///
/// - Users with Music disabled mount nothing (no `<audio>` decks, engine, listeners, sheets, or CSS).
/// - Users with Music enabled keep `<audio>` deck(s), JS engine, arbiter hook, reconnect resync,
///   and revocation cleanup mounted so first-tap playback from Chat/Command Palette unlocks audio
///   synchronously on iPhone/iPad; modal sheets, UI listeners, Music CSS, and saved-queue hydration
///   stay deferred until Music is opened/played or the initial non-Music page settles.
#[component]
pub fn MusicPlayerHost() -> impl IntoView {
    let music = music_ctx().unwrap_or_else(provide_music_context);
    let app = use_context::<AppContext>();
    let side = use_context::<crate::music::library_side::LibrarySide>();

    let music_allowed = Memo::new(move |_| {
        app.is_none_or(|a| {
            a.session
                .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed))
        })
    });

    let needs_ui = Memo::new(move |_| {
        should_activate_music_ui(
            music_allowed.get(),
            app.is_some_and(|a| a.route.get() == crate::Route::Music),
            app.is_some_and(|a| a.music_share.with(Option::is_some)),
            music.mode.get(),
            music.wants_to_play.get(),
            music.now_playing_open.get(),
            music.credits_track.with(Option::is_some),
            music.add_to_playlist.with(Option::is_some),
            music.audio_settings_open.get(),
            music.remote_handoff.with(Option::is_some),
            music.party.with(Option::is_some),
            music.party_play_prompt.with(Option::is_some),
        )
    });

    let activated = RwSignal::new(false);
    let deferred_scheduled = StoredValue::new(false);

    // Track Music access transitions in the always-mounted launcher so revoking access always
    // clears cached `LibrarySide` state, while granting access activates/hydrates cleanly.
    Effect::new(move |was_allowed: Option<bool>| {
        let allowed = music_allowed.get();
        if should_clear_music_sidebar_on_change(was_allowed, allowed) {
            if let Some(side) = side {
                side.clear();
            }
        }
        if !allowed {
            activated.set(false);
            let _ = deferred_scheduled.try_set_value(false);
        }
        allowed
    });

    Effect::new(move |_| {
        if needs_ui.get() {
            ensure_music_stylesheet();
            if !activated.get_untracked() {
                activated.set(true);
            }
        }
    });

    // Hydrate Music prefs & saved queue immediately once Music is active, or defer until after the
    // initial non-Music page has rendered so Music requests never contend with startup.
    if let Some(app) = app {
        Effect::new(move |_| {
            if !music_allowed.get() {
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
                        prefetch_music_stylesheet();
                        music.ensure_hydrated();
                    }
                });
            }
        });

        // Catch up on queue/party changes made elsewhere while the live connection was down, even
        // before Music UI has been opened in this tab.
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

    let ui_ready =
        Memo::new(move |_| music_allowed.get() && activated.get() && music_stylesheet_ready());

    view! {
        <Show when=move || music_allowed.get()>
            <MusicAudioHost music=music ui_ready=ui_ready />
        </Show>
    }
}

/// Persistent audio-engine wrapper kept mounted whenever Music access is allowed so `<audio>`
/// decks exist before the user's very first tap (required for iOS/iPadOS gesture unlock).
#[component]
fn MusicAudioHost(music: MusicUiContext, ui_ready: Memo<bool>) -> impl IntoView {
    let is_ios = music.is_apple_mobile;

    let deck_a_ref = NodeRef::<leptos::html::Audio>::new();
    let deck_b_ref = NodeRef::<leptos::html::Audio>::new();
    let engine_handle = StoredValue::new_local(None::<MusicEngineHandle>);
    let lifecycle_listeners = StoredValue::new_local(Vec::<EventListener>::new());
    let arbiter_guard = StoredValue::new_local(None::<PauseHookGuard>);
    let sleep_interval = StoredValue::new_local(None::<Interval>);

    // Register Music's arbiter pause hook for the host's lifetime.
    {
        let guard = playback_arbiter().register(PlayerSource::Music, move || {
            music.pause_from_arbiter();
        });
        arbiter_guard.set_value(Some(guard));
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

    // Keep the JS audio engine synchronized reactively whenever prefs or party state change.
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

    // Core playback flush & network lifecycle listeners (kept with the audio decks).
    if let Some(window) = web_sys::window() {
        let mut listeners = vec![
            EventListener::new(&window, "online", move |_| music.on_network_online()),
            EventListener::new(&window, "offline", move |_| music.on_network_offline()),
            EventListener::new(&window, "pagehide", move |_| music.flush_unload()),
        ];
        if let Some(doc) = window.document() {
            let doc_clone = doc.clone();
            listeners.push(EventListener::new(&doc, "visibilitychange", move |_| {
                if doc_clone.visibility_state() == web_sys::VisibilityState::Hidden {
                    music.flush_hidden();
                }
            }));
        }
        lifecycle_listeners.set_value(listeners);
    }

    on_cleanup(move || {
        lifecycle_listeners.set_value(Vec::new());
        sleep_interval.set_value(None);
        arbiter_guard.set_value(None);
        music.flush_unload();
        engine_handle.set_value(None);
        music.close_player();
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

            <Show when=move || ui_ready.get()>
                <MusicPlayerHostUi music=music />
            </Show>
        </div>
    }
}

/// Deferred Music UI subtree (banners, mini player, modal sheets, and UI scroll/resize/shortcut
/// listeners). Mounted only once Music activates and its split stylesheet is ready.
#[component]
fn MusicPlayerHostUi(music: MusicUiContext) -> impl IntoView {
    let app = use_context::<AppContext>();
    let ui_listeners = StoredValue::new_local(Vec::<EventListener>::new());

    if let Some(window) = web_sys::window() {
        let mut listeners = Vec::new();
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
        }
        ui_listeners.set_value(listeners);
    }

    // Global Music keyboard shortcuts consistent with McHub.
    let tube = tube_ctx();
    let key_handle = window_event_listener(ev::keydown, move |ev| {
        handle_music_shortcut(music, app, tube, &ev);
    });

    on_cleanup(move || {
        key_handle.remove();
        ui_listeners.set_value(Vec::new());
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
        <>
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
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_css_status_retries_after_error_and_stays_loaded() {
        assert!(MusicCssStatus::Idle.should_start_load());
        assert!(!MusicCssStatus::Loading.should_start_load());
        assert!(!MusicCssStatus::Loaded.should_start_load());
        assert!(MusicCssStatus::Failed.should_start_load());

        assert_eq!(MusicCssStatus::Loading.on_error(), MusicCssStatus::Failed);
        assert_eq!(MusicCssStatus::Failed.on_load(), MusicCssStatus::Loaded);
        assert_eq!(MusicCssStatus::Loaded.on_error(), MusicCssStatus::Loaded);
    }

    #[test]
    fn sidebar_clears_only_when_music_access_is_revoked() {
        assert!(!should_clear_music_sidebar_on_change(None, false));
        assert!(!should_clear_music_sidebar_on_change(None, true));
        assert!(!should_clear_music_sidebar_on_change(Some(false), false));
        assert!(!should_clear_music_sidebar_on_change(Some(true), true));
        assert!(should_clear_music_sidebar_on_change(Some(true), false));
    }

    #[test]
    fn launcher_activates_music_ui_only_when_allowed_and_needed() {
        // Inactive on non-Music routes while idle.
        assert!(!should_activate_music_ui(
            true,
            false,
            false,
            MusicPlayerMode::Off,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ));
        // Never activates when Music access is disallowed.
        assert!(!should_activate_music_ui(
            false,
            true,
            true,
            MusicPlayerMode::Mini,
            true,
            true,
            true,
            true,
            true,
            true,
            true,
            true,
        ));
        // Activates immediately on /music, on play intent, or when mini player / sheet opens.
        assert!(should_activate_music_ui(
            true,
            true,
            false,
            MusicPlayerMode::Off,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ));
        assert!(should_activate_music_ui(
            true,
            false,
            false,
            MusicPlayerMode::Off,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ));
        assert!(should_activate_music_ui(
            true,
            false,
            false,
            MusicPlayerMode::Mini,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ));
    }

    #[test]
    fn music_stylesheet_state_tracks_load_and_failure_in_reactive_owner() {
        Owner::new().with(|| {
            let state = MusicStylesheetState::new();
            assert!(!state.is_ready());
            state.mark_failed();
            assert!(!state.is_ready());
            assert!(state.status.get_untracked().should_start_load());
            state.mark_loaded();
            assert!(state.is_ready());
            assert!(!state.status.get_untracked().should_start_load());
        });
    }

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
