//! Persistent Music mini-player dock component (z-index 72).
//!
//! Renders a responsive bottom dock bar on desktop and a compact bar stacked cleanly above
//! the mobile tab bar on phones (`<= 768px`), coexisting with the YouTube mini player and
//! never covering page content.

use leptos::prelude::*;
use mchub_models::{MusicPartyRoom, MusicRepeatMode};
use wasm_bindgen::JsCast;

use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, ExplicitBadge, MusicArtwork, MusicArtworkShape,
};
use crate::music::state::{MusicLoadState, MusicSleepTimer, MusicUiContext};
use crate::AppContext;

/// True when playback has stopped on the last track while similar Autoplay songs are still
/// loading, so the mini player shows a calm waiting state instead of looking paused or errored.
/// False while a chosen song is still loading or refilling its buffer.
pub(crate) fn is_waiting_for_autoplay(
    playing: bool,
    wants_to_play: bool,
    buffering: bool,
    autoplay_loading: bool,
    queue_ended: bool,
    load_state: &MusicLoadState,
) -> bool {
    autoplay_loading
        && !playing
        && wants_to_play
        && !buffering
        && !queue_ended
        && !matches!(
            load_state,
            MusicLoadState::Loading | MusicLoadState::Failed(_)
        )
}

/// Position shown in the mini player and Now Playing scrubber.
///
/// While a different song is still being fetched (`load_state == Loading` and the loaded audio
/// in `playback` does not match the current track), show `0:00` instead of a stale position from
/// a prior song or an unstarted queue entry.
pub(crate) fn displayed_position_ms(
    position_ms: u64,
    duration_ms: u64,
    playing: bool,
    load_state: &MusicLoadState,
    current_track_ref: Option<&str>,
    loaded_track_ref: Option<&str>,
) -> u64 {
    let loading_new_song = matches!(load_state, MusicLoadState::Loading)
        && !playing
        && current_track_ref.is_some()
        && loaded_track_ref != current_track_ref;
    if loading_new_song {
        0
    } else {
        position_ms.min(duration_ms)
    }
}

/// True when a Listen Together room is running and the current user is a guest in a host-only room
/// (so skip, seek, shuffle, and repeat stay disabled with an explanation).
pub(crate) fn is_party_controls_locked(
    room: Option<&MusicPartyRoom>,
    me_user_id: Option<&str>,
) -> bool {
    let Some(room) = room else {
        return false;
    };
    let is_host = me_user_id.is_some_and(|me| me == room.host_user_id);
    !(is_host || room.shared_controls)
}

/// Only the host can start this room and has it paused: Play would do nothing here. After a pause
/// on this device alone it still means "join again".
pub(crate) fn is_waiting_for_host(
    room: Option<&MusicPartyRoom>,
    me_user_id: Option<&str>,
    paused_here: bool,
) -> bool {
    !paused_here
        && is_party_controls_locked(room, me_user_id)
        && room.is_some_and(|room| room.is_paused)
}

fn format_sleep_badge(timer: MusicSleepTimer, remaining_secs: Option<u64>) -> Option<String> {
    match timer {
        MusicSleepTimer::Off => None,
        MusicSleepTimer::EndOfTrack => Some("End of song".to_string()),
        MusicSleepTimer::EndOfAlbum => Some("End of album".to_string()),
        MusicSleepTimer::UntilEpochMs(_) => {
            let secs = remaining_secs.unwrap_or(0);
            let mins = secs / 60;
            let rem = secs % 60;
            if mins > 0 {
                Some(format!("{mins}:{rem:02}"))
            } else {
                Some(format!("{rem}s"))
            }
        }
    }
}

#[component]
pub fn MusicMiniPlayer(music: MusicUiContext) -> impl IntoView {
    let app = use_context::<AppContext>();
    let progress_track_ref = NodeRef::<leptos::html::Div>::new();
    let dragging = RwSignal::new(false);
    let drag_fraction = RwSignal::new(None::<f64>);

    let current_track = Memo::new(move |_| {
        music.queue.with(|q| {
            let idx = q.current? as usize;
            q.items.get(idx).map(|e| e.track.clone())
        })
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

    let shown_ms = Memo::new(move |_| {
        let dur = music.duration_ms.get();
        match (dragging.get(), drag_fraction.get()) {
            (true, Some(frac)) if dur > 0 => (frac.clamp(0.0, 1.0) * dur as f64).round() as u64,
            _ => {
                let pos = music.position_ms.get();
                let playing = music.playing.get();
                let load_state = music.load_state.get();
                current_track.with(|t| {
                    let cur_ref = t.as_ref().map(|x| x.track_ref.as_str());
                    music.playback.with(|pb| {
                        let loaded_ref = pb.as_ref().map(|p| p.track_ref.as_str());
                        displayed_position_ms(pos, dur, playing, &load_state, cur_ref, loaded_ref)
                    })
                })
            }
        }
    });

    // When the bar already shows a playback failure or autoplay block, dismiss the duplicate toast
    // from `MusicUiContext` so the listener sees the message once.
    Effect::new(move |_| {
        let Some(app) = app else {
            return;
        };
        if current_track.with(Option::is_none) {
            return;
        }
        let failed_msg = match music.load_state.get() {
            MusicLoadState::Failed(msg) => Some(msg),
            _ => None,
        };
        let autoplay_blocked = music.autoplay_blocked.get();
        let duplicate = app.toast.with(|slot| {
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
            app.dismiss_toast();
        }
    });

    let progress_pct = Memo::new(move |_| {
        let dur = music.duration_ms.get();
        if dur == 0 {
            0.0f64
        } else {
            ((shown_ms.get() as f64 / dur as f64) * 100.0).clamp(0.0, 100.0)
        }
    });

    let is_shuffled = Memo::new(move |_| music.queue.with(|q| q.shuffle));
    let song_failed = Memo::new(move |_| {
        music
            .load_state
            .with(|s| matches!(s, MusicLoadState::Failed(_)))
    });
    let repeat_mode = Memo::new(move |_| music.queue.with(|q| q.repeat));
    let is_favorite = Memo::new(move |_| current_track.get().is_some_and(|t| t.state.favorite));

    let fraction_from_client_x = move |client_x: i32| -> Option<f64> {
        let el = progress_track_ref.get_untracked()?;
        let rect = el.get_bounding_client_rect();
        if rect.width() <= 0.0 {
            return None;
        }
        Some(((f64::from(client_x) - rect.left()) / rect.width()).clamp(0.0, 1.0))
    };

    let on_progress_pointerdown = move |ev: web_sys::PointerEvent| {
        if ev.button() != 0 || party_controls_locked.get_untracked() {
            return;
        }
        if music.duration_ms.get_untracked() == 0 {
            return;
        }
        if let Some(el) = ev
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
        dragging.set(true);
        drag_fraction.set(fraction_from_client_x(ev.client_x()));
    };

    let on_progress_pointermove = move |ev: web_sys::PointerEvent| {
        if dragging.get_untracked() {
            drag_fraction.set(fraction_from_client_x(ev.client_x()));
        }
    };

    let on_progress_pointerup = move |ev: web_sys::PointerEvent| {
        if dragging.get_untracked() {
            dragging.set(false);
            let frac =
                fraction_from_client_x(ev.client_x()).or_else(|| drag_fraction.get_untracked());
            drag_fraction.set(None);
            if !party_controls_locked.get_untracked() {
                let dur = music.duration_ms.get_untracked();
                if let Some(f) = frac.filter(|_| dur > 0) {
                    let ms = (f.clamp(0.0, 1.0) * dur as f64).round() as u64;
                    music.seek_ms(ms);
                }
            }
        }
    };

    let on_progress_pointercancel = move |_| {
        dragging.set(false);
        drag_fraction.set(None);
    };

    let on_progress_keydown = move |ev: web_sys::KeyboardEvent| {
        if party_controls_locked.get_untracked() {
            return;
        }
        let dur = music.duration_ms.get_untracked();
        if dur == 0 {
            return;
        }
        match ev.key().as_str() {
            "ArrowRight" | "ArrowUp" => {
                ev.prevent_default();
                music.seek_by_ms(5_000);
            }
            "ArrowLeft" | "ArrowDown" => {
                ev.prevent_default();
                music.seek_by_ms(-5_000);
            }
            "PageUp" => {
                ev.prevent_default();
                music.seek_by_ms(15_000);
            }
            "PageDown" => {
                ev.prevent_default();
                music.seek_by_ms(-15_000);
            }
            "Home" => {
                ev.prevent_default();
                music.seek_ms(0);
            }
            "End" => {
                ev.prevent_default();
                music.seek_ms(dur);
            }
            _ => {}
        }
    };

    let is_ios = music.is_apple_mobile;

    view! {
        {move || {
            current_track.get().map(|track| {
                let title = track.title.clone();
                let artist = track.artist_display();
                let art = track.art.clone();
                let explicit = track.explicit;
                let track_open_label = format!("Open Now Playing: {title} by {artist}");

                view! {
                    <section
                        class="mu-mini-player"
                        data-failed=move || song_failed.get().to_string()
                        aria-label="Music mini player"
                    >
                        <div
                            class="mu-mini-progress"
                            role="slider"
                            tabindex="0"
                            data-dragging=move || dragging.get().to_string()
                            data-disabled=move || party_controls_locked.get().to_string()
                            aria-disabled=move || party_controls_locked.get().to_string()
                            aria-label=move || {
                                if party_controls_locked.get() {
                                    "Playback position (host-only room)"
                                } else {
                                    "Playback position"
                                }
                            }
                            title=move || {
                                party_controls_locked
                                    .get()
                                    .then_some("Only the host can control this room")
                            }
                            aria-valuemin="0"
                            aria-valuemax=move || music.duration_ms.get().to_string()
                            aria-valuenow=move || shown_ms.get().to_string()
                            aria-valuetext=move || {
                                format!(
                                    "{} of {}",
                                    format_duration_ms(shown_ms.get()),
                                    format_duration_ms(music.duration_ms.get()),
                                )
                            }
                            on:pointerdown=on_progress_pointerdown
                            on:pointermove=on_progress_pointermove
                            on:pointerup=on_progress_pointerup
                            on:pointercancel=on_progress_pointercancel
                            on:keydown=on_progress_keydown
                        >
                            <div
                                class="mu-mini-progress-track"
                                node_ref=progress_track_ref
                                aria-hidden="true"
                            >
                                <div
                                    class="mu-mini-progress-fill"
                                    style:width=move || format!("{:.2}%", progress_pct.get())
                                ></div>
                                <div
                                    class="mu-mini-progress-thumb"
                                    style:left=move || format!("{:.2}%", progress_pct.get())
                                ></div>
                            </div>
                        </div>

                        <div class="mu-mini-inner">
                            <div class="mu-mini-left">
                                <button
                                    type="button"
                                    class="mu-mini-track"
                                    aria-label=track_open_label
                                    title="Open Now Playing"
                                    on:click=move |_| music.open_now_playing()
                                >
                                    <span class="mu-mini-cover">
                                        <MusicArtwork
                                            art=art.clone()
                                            alt=title.clone()
                                            size=44
                                            shape=MusicArtworkShape::Square
                                            thumb=true
                                        />
                                        <span class="mu-mini-expand-icon" aria-hidden="true">
                                            <Icon name=IconName::ChevronDown class="mu-icon-up" />
                                        </span>
                                    </span>
                                    <span class="mu-mini-meta">
                                        <span class="mu-mini-title-row">
                                            <span class="mu-mini-title" title=title.clone()>
                                                {title.clone()}
                                            </span>
                                            {explicit.then(|| view! {
                                                <ExplicitBadge />
                                            })}
                                        </span>
                                        {
                                            let artist_line = artist.clone();
                                            move || {
                                                if let MusicLoadState::Failed(msg) = music.load_state.get() {
                                                    let msg_title = msg.clone();
                                                    view! {
                                                        <span
                                                            class="mu-mini-status mu-mini-status--warn"
                                                            role="status"
                                                            title=msg_title
                                                        >
                                                            {msg}
                                                        </span>
                                                    }
                                                    .into_any()
                                                } else if music.offline.get() {
                                                    view! {
                                                        <span class="mu-mini-status" role="status">
                                                            {if artist_line.is_empty() {
                                                                "Offline".to_string()
                                                            } else {
                                                                format!("Offline · {artist_line}")
                                                            }}
                                                        </span>
                                                    }
                                                    .into_any()
                                                } else if music.autoplay_blocked.get() {
                                                    view! {
                                                        <span class="mu-mini-status mu-mini-status--warn" role="status">
                                                            "Tap Play to start"
                                                        </span>
                                                    }
                                                    .into_any()
                                                } else if music.party_local_hold.get() {
                                                    view! {
                                                        <span class="mu-mini-status" role="status">
                                                            "Paused locally"
                                                        </span>
                                                    }
                                                    .into_any()
                                                } else if is_waiting_for_autoplay(
                                                    music.playing.get(),
                                                    music.wants_to_play.get(),
                                                    music.buffering.get(),
                                                    music.autoplay_loading.get(),
                                                    music.queue_ended.get(),
                                                    &music.load_state.get(),
                                                ) {
                                                    view! {
                                                        <span class="mu-mini-status" role="status">
                                                            "Finding similar songs…"
                                                        </span>
                                                    }
                                                    .into_any()
                                                } else {
                                                    let room = in_party.get();
                                                    let line = if room {
                                                        format!("Listen Together · {artist_line}")
                                                    } else {
                                                        artist_line.clone()
                                                    };
                                                    let name = artist_line.clone();
                                                    view! {
                                                        <span class="mu-mini-artist" title=line>
                                                            {room.then(|| view! {
                                                                <span>"Listen Together"</span>
                                                                <span class="mu-mini-room-dot">" · "</span>
                                                            })}
                                                            <span class:mu-mini-room-artist=room>{name}</span>
                                                        </span>
                                                    }
                                                    .into_any()
                                                }
                                            }
                                        }
                                    </span>
                                </button>
                            </div>

                            <div class="mu-mini-center">
                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-desktop-only"
                                    class:mu-mini-btn--active=move || !party_controls_locked.get() && is_shuffled.get()
                                    data-variant="ghost"
                                    disabled=move || party_controls_locked.get()
                                    aria-label=move || {
                                        if party_controls_locked.get() {
                                            "Shuffle (host-only room)"
                                        } else {
                                            "Shuffle"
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
                                    aria-pressed=move || (!party_controls_locked.get() && is_shuffled.get()).to_string()
                                    on:click=move |_| {
                                        if !party_controls_locked.get_untracked() {
                                            music.set_shuffle(!is_shuffled.get_untracked());
                                        }
                                    }
                                >
                                    <Icon name=IconName::Shuffle class="af-icon--sm" />
                                </button>

                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-desktop-only"
                                    data-variant="ghost"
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
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-btn--primary"
                                    data-wants-to-play=move || music.wants_to_play.get().to_string()
                                    aria-busy=move || {
                                        (music.wants_to_play.get()
                                            && !music.playing.get()
                                            && (music.buffering.get()
                                                || music.autoplay_loading.get()
                                                || matches!(
                                                    music.load_state.get(),
                                                    MusicLoadState::Loading
                                                )))
                                        .to_string()
                                    }
                                    disabled=move || waiting_for_host.get()
                                    title=move || waiting_for_host.get().then_some("The host has paused the room")
                                    aria-label=move || {
                                        if waiting_for_host.get() {
                                            "Play (waiting for the host)"
                                        } else if song_failed.get() {
                                            "Retry"
                                        } else if is_waiting_for_autoplay(
                                            music.playing.get(),
                                            music.wants_to_play.get(),
                                            music.buffering.get(),
                                            music.autoplay_loading.get(),
                                            music.queue_ended.get(),
                                            &music.load_state.get(),
                                        ) {
                                            "Finding similar songs, pause"
                                        } else if music.playing.get() || music.wants_to_play.get() {
                                            if in_party.get() {
                                                "Pause on this device"
                                            } else {
                                                "Pause"
                                            }
                                        } else if in_party.get() && music.party_local_hold.get() {
                                            "Rejoin room playback"
                                        } else {
                                            "Play"
                                        }
                                    }
                                    on:click=move |_| {
                                        if song_failed.get_untracked() {
                                            music.retry_current();
                                        } else {
                                            music.toggle();
                                        }
                                    }
                                >
                                    {move || {
                                        // Playing a song that failed is trying it again.
                                        if song_failed.get() {
                                            return view! { <Icon name=IconName::RefreshCw /> }.into_any();
                                        }
                                        let loading_with_intent = music.wants_to_play.get()
                                            && !music.playing.get()
                                            && (music.buffering.get()
                                                || music.autoplay_loading.get()
                                                || matches!(
                                                    music.load_state.get(),
                                                    MusicLoadState::Loading
                                                ));
                                        if loading_with_intent {
                                            view! {
                                                <span class="mh-spinner" aria-hidden="true"></span>
                                            }
                                            .into_any()
                                        } else if music.playing.get() || music.wants_to_play.get() {
                                            view! {
                                                <Icon name=IconName::Pause class="mu-icon-solid" />
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <Icon name=IconName::Play class="mu-icon-solid" />
                                            }
                                            .into_any()
                                        }
                                    }}
                                </button>

                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-mini-btn"
                                    data-variant="ghost"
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
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-desktop-only"
                                    class:mu-mini-btn--active=move || !party_controls_locked.get() && repeat_mode.get() != MusicRepeatMode::Off
                                    data-variant="ghost"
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
                                    aria-pressed=move || {
                                        (!party_controls_locked.get() && repeat_mode.get() != MusicRepeatMode::Off).to_string()
                                    }
                                    on:click=move |_| {
                                        if !party_controls_locked.get_untracked() {
                                            music.cycle_repeat();
                                        }
                                    }
                                >
                                    {move || match repeat_mode.get() {
                                        MusicRepeatMode::One => {
                                            view! { <Icon name=IconName::Repeat1 class="af-icon--sm" /> }
                                                .into_any()
                                        }
                                        _ => {
                                            view! { <Icon name=IconName::Repeat class="af-icon--sm" /> }
                                                .into_any()
                                        }
                                    }}
                                </button>
                            </div>

                            <div class="mu-mini-right">
                                <span class="mu-mini-time mu-mini-desktop-only" aria-hidden="true">
                                    {move || {
                                        let pos = format_duration_ms(shown_ms.get());
                                        let dur = format_duration_ms(music.duration_ms.get());
                                        format!("{pos} / {dur}")
                                    }}
                                </span>

                                {move || {
                                    let in_room_page = app.is_some_and(|a| {
                                        a.path.with(|p| p.starts_with("/music/friends"))
                                    });
                                    music.party.get().filter(|_| !in_room_page).map(|room| {
                                        let count = room.participants.len();
                                        let aria = format!("Open Listen Together room, {count} listening");
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-mini-party-pill"
                                                aria-label=aria
                                                title="Open Listen Together room"
                                                on:click=move |_| {
                                                    if let Some(a) = app {
                                                        a.navigate("/music/friends");
                                                    }
                                                }
                                            >
                                                <span class="mu-mini-party-pill-inner">
                                                    <Icon name=IconName::Users class="af-icon--sm" />
                                                    <span>{count}</span>
                                                </span>
                                            </button>
                                        }
                                    })
                                }}

                                {move || {
                                    format_sleep_badge(
                                        music.sleep_timer.get(),
                                        music.sleep_remaining_secs.get(),
                                    )
                                    .map(|label| {
                                        let aria = format!("Cancel sleep timer ({label})");
                                        view! {
                                            <button
                                                type="button"
                                                class="mu-mini-sleep-pill mu-mini-desktop-only"
                                                aria-label=aria
                                                title="Click to cancel sleep timer"
                                                on:click=move |_| {
                                                    music.set_sleep_timer(MusicSleepTimer::Off);
                                                }
                                            >
                                                <Icon name=IconName::Timer class="af-icon--sm" />
                                                <span class="mu-mini-sleep-text">{label}</span>
                                            </button>
                                        }
                                    })
                                }}

                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-fav"
                                    class:mu-mini-btn--active=move || is_favorite.get()
                                    data-variant="ghost"
                                    disabled=move || music.favorite_busy.get()
                                    aria-label=move || {
                                        if is_favorite.get() {
                                            "Remove from Favorites"
                                        } else {
                                            "Favorite song"
                                        }
                                    }
                                    aria-pressed=move || is_favorite.get().to_string()
                                    on:click=move |_| music.toggle_favorite_current()
                                >
                                    <Icon name=IconName::Heart class="af-icon--sm" />
                                </button>

                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-desktop-only"
                                    data-variant="ghost"
                                    aria-label="Lyrics"
                                    title="Lyrics"
                                    on:click=move |_| {
                                        music.queue_drawer_open.set(false);
                                        music.lyrics_open.set(true);
                                        music.open_now_playing();
                                    }
                                >
                                    <Icon name=IconName::Quote class="af-icon--sm" />
                                </button>

                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-desktop-only"
                                    class:mu-mini-btn--active=move || music.queue_drawer_open.get()
                                    data-variant="ghost"
                                    aria-label="Playing Next queue"
                                    title="Playing Next"
                                    aria-pressed=move || music.queue_drawer_open.get().to_string()
                                    on:click=move |_| {
                                        let next = !music.queue_drawer_open.get_untracked();
                                        music.queue_drawer_open.set(next);
                                        if next {
                                            music.lyrics_open.set(false);
                                            music.open_now_playing();
                                        }
                                    }
                                >
                                    <Icon name=IconName::List class="af-icon--sm" />
                                </button>

                                {(!is_ios).then(|| {
                                    view! {
                                        <VolumeControl music=music class="mu-mini-desktop-only" />
                                    }
                                })}

                                <button
                                    type="button"
                                    class="af-v2-icon-btn mu-mini-btn mu-mini-desktop-only"
                                    data-variant="ghost"
                                    aria-label="Close music player"
                                    on:click=move |_| music.close_player()
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </div>
                        </div>
                    </section>
                }
            })
        }}
    }
}

/// Mute button and volume slider, in the small player and on the Listen Together page.
#[component]
pub(crate) fn VolumeControl(music: MusicUiContext, class: &'static str) -> impl IntoView {
    view! {
        <div class=format!("mu-mini-volume {class}")>
            <button
                type="button"
                class="af-v2-icon-btn mu-mini-btn"
                data-variant="ghost"
                aria-label=move || {
                    if music.muted.get() || music.volume.get() <= 0.001 {
                        "Unmute"
                    } else {
                        "Mute"
                    }
                }
                on:click=move |_| music.toggle_mute()
            >
                {move || {
                    let muted = music.muted.get();
                    let vol = music.volume.get();
                    if muted || vol <= 0.001 {
                        view! { <Icon name=IconName::VolumeX class="af-icon--sm" /> }.into_any()
                    } else if vol < 0.5 {
                        view! { <Icon name=IconName::Volume1 class="af-icon--sm" /> }.into_any()
                    } else {
                        view! { <Icon name=IconName::Volume2 class="af-icon--sm" /> }.into_any()
                    }
                }}
            </button>
            <span
                class="mu-range"
                style:--mu-range=move || {
                    let vol = if music.muted.get() { 0.0 } else { music.volume.get() };
                    format!("{:.3}", vol.clamp(0.0, 1.0))
                }
            >
                <input
                    type="range"
                    class="mu-mini-volume-slider"
                    min="0"
                    max="100"
                    step="1"
                    aria-label="Volume"
                    prop:value=move || {
                        if music.muted.get() {
                            "0".to_string()
                        } else {
                            ((music.volume.get() * 100.0).round() as u32).to_string()
                        }
                    }
                    on:input=move |ev| {
                        if let Ok(pct) = event_target_value(&ev).parse::<f64>() {
                            music.set_volume((pct / 100.0).clamp(0.0, 1.0));
                        }
                    }
                />
            </span>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_waits_only_for_a_host_who_paused_the_room() {
        let mut room = MusicPartyRoom {
            host_user_id: "host".into(),
            is_paused: true,
            ..Default::default()
        };
        assert!(is_waiting_for_host(Some(&room), Some("guest"), false));
        assert!(!is_waiting_for_host(Some(&room), Some("host"), false));
        assert!(!is_waiting_for_host(Some(&room), Some("guest"), true));
        room.shared_controls = true;
        assert!(!is_waiting_for_host(Some(&room), Some("guest"), false));
        room.shared_controls = false;
        room.is_paused = false;
        assert!(!is_waiting_for_host(Some(&room), Some("guest"), false));
        assert!(!is_waiting_for_host(None, Some("guest"), false));
    }

    #[test]
    fn party_controls_lock_only_guests_in_host_only_rooms() {
        assert!(!is_party_controls_locked(None, Some("u_guest")));
        let mut room = MusicPartyRoom {
            code: "ABCD12".to_string(),
            host_user_id: "u_host".to_string(),
            shared_controls: false,
            ..Default::default()
        };
        assert!(!is_party_controls_locked(Some(&room), Some("u_host")));
        assert!(is_party_controls_locked(Some(&room), Some("u_guest")));
        room.shared_controls = true;
        assert!(!is_party_controls_locked(Some(&room), Some("u_guest")));
    }

    #[test]
    fn waiting_for_autoplay_detects_end_of_queue_loading_without_showing_paused_or_error() {
        assert!(is_waiting_for_autoplay(
            false,
            true,
            false,
            true,
            false,
            &MusicLoadState::Ready
        ));
        // Still playing last track during look-ahead prefetch -> not waiting yet.
        assert!(!is_waiting_for_autoplay(
            true,
            true,
            false,
            true,
            false,
            &MusicLoadState::Ready
        ));
        // Chosen song is still loading -> must not say "Finding similar songs…".
        assert!(!is_waiting_for_autoplay(
            false,
            true,
            false,
            true,
            false,
            &MusicLoadState::Loading
        ));
        // Chosen song is refilling its buffer -> must not say "Finding similar songs…".
        assert!(!is_waiting_for_autoplay(
            false,
            true,
            true,
            true,
            false,
            &MusicLoadState::Ready
        ));
        // User explicitly paused -> not waiting.
        assert!(!is_waiting_for_autoplay(
            false,
            false,
            false,
            true,
            false,
            &MusicLoadState::Ready
        ));
        // Playback error takes priority over waiting banner.
        assert!(!is_waiting_for_autoplay(
            false,
            true,
            false,
            true,
            false,
            &MusicLoadState::Failed("err".into())
        ));
    }

    #[test]
    fn displayed_position_resets_to_zero_while_fetching_a_new_song() {
        // Fetching a new song that has not loaded yet -> 0:00 even if position_ms had a prior time.
        assert_eq!(
            displayed_position_ms(
                1_200,
                30_000,
                false,
                &MusicLoadState::Loading,
                Some("trk_new"),
                Some("trk_old"),
            ),
            0
        );
        assert_eq!(
            displayed_position_ms(
                1_200,
                30_000,
                false,
                &MusicLoadState::Loading,
                Some("trk_new"),
                None,
            ),
            0
        );
        // Refreshing the already-loaded track keeps its current position.
        assert_eq!(
            displayed_position_ms(
                14_000,
                30_000,
                false,
                &MusicLoadState::Loading,
                Some("trk_same"),
                Some("trk_same"),
            ),
            14_000
        );
        // Restored paused track before pressing Play keeps its saved position.
        assert_eq!(
            displayed_position_ms(
                8_000,
                30_000,
                false,
                &MusicLoadState::Idle,
                Some("trk_saved"),
                None,
            ),
            8_000
        );
    }
}
