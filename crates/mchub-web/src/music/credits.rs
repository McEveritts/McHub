//! Song credits & detailed song info sheet (`GET /api/hub/music/tracks/{ref}/credits`).
//!
//! Mounted once inside `<MusicPlayerHost/>` so any track menu
//! or Now Playing can open credits by setting `music.credits_track`.
//! Also provides shared modal focus-trap & YouTube music-video handoff helpers used by
//! Now Playing and Audio Settings.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{MusicCredits, MusicPlayback, MusicTrack};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{encode_uri_component, get_json_cancellable, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    close_music_sheet_history, format_duration_ms, navigate_from_music_sheet,
    open_music_sheet_history, ExplicitBadge, MusicArtwork, MusicArtworkShape,
};
use crate::music::state::music_ctx;
use crate::tube::tube_ctx;
use crate::AppContext;

// =============================================================================================
// Shared modal accessibility & video-handoff helpers
// =============================================================================================

fn is_focusable(el: &web_sys::Element) -> bool {
    if el.get_attribute("disabled").is_some()
        || el.get_attribute("aria-hidden").as_deref() == Some("true")
    {
        return false;
    }
    if let Some(ti) = el.get_attribute("tabindex") {
        return ti.trim() != "-1";
    }
    let tag = el.tag_name();
    tag.eq_ignore_ascii_case("button")
        || tag.eq_ignore_ascii_case("input")
        || tag.eq_ignore_ascii_case("select")
        || tag.eq_ignore_ascii_case("textarea")
        || (tag.eq_ignore_ascii_case("a") && el.get_attribute("href").is_some())
}

fn collect_focusables(root: &web_sys::Element, out: &mut Vec<web_sys::HtmlElement>) {
    let mut child = root.first_element_child();
    while let Some(el) = child {
        if is_focusable(&el) {
            if let Ok(html_el) = el.clone().dyn_into::<web_sys::HtmlElement>() {
                if html_el.offset_parent().is_some()
                    || html_el.get_bounding_client_rect().width() > 0.0
                {
                    out.push(html_el);
                }
            }
        }
        collect_focusables(&el, out);
        child = el.next_element_sibling();
    }
}

pub(crate) fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

pub(crate) fn restore_focus(trigger: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>) {
    if let Some(Some(el)) = trigger.try_get_value() {
        if el.is_connected() {
            let _ = el.focus();
        }
    }
    let _ = trigger.try_set_value(None);
}

pub(crate) fn focus_first_in(dialog: &web_sys::Element) {
    let mut focusables = Vec::new();
    collect_focusables(dialog, &mut focusables);
    if let Some(first) = focusables.first() {
        let _ = first.focus();
    } else if let Ok(html) = dialog.clone().dyn_into::<web_sys::HtmlElement>() {
        let _ = html.focus();
    }
}

pub(crate) fn trap_dialog_focus(ev: &leptos::ev::KeyboardEvent, dialog: &web_sys::Element) {
    if ev.key() != "Tab" {
        return;
    }
    let mut focusables = Vec::new();
    collect_focusables(dialog, &mut focusables);
    let (Some(first), Some(last)) = (focusables.first(), focusables.last()) else {
        return;
    };
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let active_in_dialog = active
        .as_ref()
        .is_some_and(|el| dialog.contains(Some(el.as_ref())));

    if !active_in_dialog {
        ev.prevent_default();
        let target = if ev.shift_key() { last } else { first };
        let _ = target.focus();
        return;
    }

    if ev.shift_key() {
        if active.as_deref() == Some(first.as_ref()) {
            ev.prevent_default();
            let _ = last.focus();
        }
    } else if active.as_deref() == Some(last.as_ref()) {
        ev.prevent_default();
        let _ = first.focus();
    }
}

/// Returns `true` when the user prefers reduced motion.
pub(crate) fn prefers_reduced_motion() -> bool {
    web_sys::window()
        .and_then(|w| {
            w.match_media("(prefers-reduced-motion: reduce)")
                .ok()
                .flatten()
        })
        .is_some_and(|mql| mql.matches())
}

/// Computes a sensible YouTube music-video handoff start position in seconds.
///
/// Starts from 0 (`None`) if the track is within the first 3 seconds or last 5 seconds;
/// otherwise starts at the current elapsed second.
pub fn handoff_video_start_secs(position_ms: u64, duration_ms: u64) -> Option<u64> {
    if position_ms < 3_000 {
        return None;
    }
    if duration_ms > 0 && duration_ms.saturating_sub(position_ms) < 5_000 {
        return None;
    }
    Some(position_ms / 1_000)
}

/// Resolves the best available YouTube music video id for `track` from the track metadata or
/// active playback payload.
pub fn resolve_music_video_id(
    track: &MusicTrack,
    playback: Option<&MusicPlayback>,
) -> Option<String> {
    track
        .music_video_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            playback
                .filter(|pb| pb.track_ref == track.track_ref)
                .and_then(|pb| pb.music_video_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            if track.is_video {
                track
                    .video_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            } else {
                None
            }
        })
}

/// Everyday name of an audio format ("AAC"), or the type as sent when it is an unknown one.
fn audio_format_label(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    let known = [
        ("opus", "Opus"),
        ("flac", "FLAC"),
        ("mp4", "AAC"),
        ("aac", "AAC"),
        ("mpeg", "MP3"),
        ("mp3", "MP3"),
        ("vorbis", "Ogg Vorbis"),
        ("ogg", "Ogg"),
        ("wav", "WAV"),
    ];
    known
        .iter()
        .find(|(part, _)| lower.contains(part))
        .map_or_else(|| mime.to_string(), |(_, name)| (*name).to_string())
}

/// Formats disc & track numbers cleanly (e.g. `"Disc 2 · Track 4"` or `"Track 3"`).
pub fn format_disc_track(disc_no: Option<u16>, track_no: Option<u16>) -> Option<String> {
    match (disc_no, track_no) {
        (Some(d), Some(t)) if d > 1 => Some(format!("Disc {d} · Track {t}")),
        (_, Some(t)) => Some(format!("Track {t}")),
        (Some(d), None) => Some(format!("Disc {d}")),
        (None, None) => None,
    }
}

/// Formats `MusicPlayback::loudness_centi_db` (hundredths of dB) cleanly.
pub fn format_loudness_centi_db(centi_db: Option<i32>) -> Option<String> {
    let raw = centi_db?;
    let whole = raw / 100;
    let frac = (raw % 100).abs() / 10;
    if raw < 0 && whole == 0 {
        Some(format!("-0.{frac} dB"))
    } else {
        Some(format!("{whole}.{frac} dB"))
    }
}

/// Pauses Music, closes Now Playing & Credits, and hands off to the YouTube player at a sensible
/// playback position.
pub(crate) fn switch_to_music_video(video_id: &str, start_secs: Option<u64>) {
    if let Some(music) = music_ctx() {
        music.pause();
        music.credits_track.set(None);
        music.close_now_playing();
    }
    if let Some(tube) = tube_ctx() {
        tube.play_video(video_id, start_secs);
    } else if let Some(app) = use_context::<AppContext>() {
        let path = match start_secs {
            Some(t) if t > 0 => format!("/watch?v={}&t={t}", encode_uri_component(video_id)),
            _ => format!("/watch?v={}", encode_uri_component(video_id)),
        };
        navigate_from_music_sheet(&app, &path);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CreditsFetchState {
    Idle,
    Loading,
    Ready(MusicCredits),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreditsTab {
    Credits,
    Info,
}

/// Full-featured Song Credits & Song Info modal sheet driven by `music.credits_track`.
#[component]
pub fn MusicCreditsSheet() -> impl IntoView {
    let Some(music) = music_ctx() else {
        return ().into_any();
    };
    let app = use_context::<AppContext>();

    let fetch_state = RwSignal::new(CreditsFetchState::Idle);
    let active_tab = RwSignal::new(CreditsTab::Credits);
    let reload_nonce = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let sheet_history_id = StoredValue::new(None::<u64>);
    let backdrop_pressed = StoredValue::new(false);

    let open = Memo::new(move |_| music.credits_track.with(Option::is_some));

    // Focus trap setup, shared back-stack registration / restore + credits fetch when `credits_track` changes.
    Effect::new(move |prev_ref: Option<Option<String>>| {
        let _nonce = reload_nonce.get();
        let track = music.credits_track.get();
        let next_ref = track.as_ref().map(|t| t.track_ref.clone());

        let was_open = prev_ref.as_ref().is_some_and(Option::is_some);
        let is_open = next_ref.is_some();

        if is_open && !was_open {
            let id = open_music_sheet_history(move |navigating_away| {
                let _ = sheet_history_id.try_set_value(None);
                if navigating_away {
                    let _ = trigger_el.try_set_value(None);
                }
                let _ = music.credits_track.try_set(None);
            });
            let _ = sheet_history_id.try_set_value(id);
            trigger_el.set_value(active_html_element());
            active_tab.set(CreditsTab::Credits);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                    focus_first_in(el.as_ref());
                }
            });
        } else if !is_open && was_open {
            if let Some(id) = sheet_history_id.try_get_value().flatten() {
                let _ = sheet_history_id.try_set_value(None);
                close_music_sheet_history(id);
            }
            restore_focus(trigger_el);
        }

        let Some(tref) = next_ref.clone() else {
            canceler.with_value(RequestCanceler::abort);
            fetch_state.set(CreditsFetchState::Idle);
            return next_ref;
        };

        fetch_state.set(CreditsFetchState::Loading);
        let req_canceler = canceler.get_value();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/tracks/{}/credits",
                encode_uri_component(&tref)
            );
            let Some(res) = get_json_cancellable::<MusicCredits>(&url, &req_canceler).await else {
                return;
            };
            match res {
                Ok(credits) => {
                    let _ = fetch_state.try_set(CreditsFetchState::Ready(credits));
                }
                Err(err) => {
                    let _ = fetch_state.try_set(CreditsFetchState::Error(err.message));
                }
            }
        });

        next_ref
    });

    on_cleanup(move || {
        canceler.with_value(RequestCanceler::abort);
        if let Some(id) = sheet_history_id.try_get_value().flatten() {
            let _ = sheet_history_id.try_set_value(None);
            close_music_sheet_history(id);
        }
    });

    let close = move || {
        music.credits_track.set(None);
    };

    view! {
        <Show when=move || open.get()>
            {move || {
                let track = music.credits_track.get()?;
                let track_ref = track.track_ref.clone();
                let title = track.title.clone();
                let artist_text = track.artist_display();
                let album_ref = track.album.clone();
                let album_id_footer = album_ref.as_ref().and_then(|a| a.id.clone());
                let artists = track.artists.clone();
                let dur = track.duration_ms.map(format_duration_ms);
                let disc_track = format_disc_track(track.disc_no, track.track_no);
                let playback_for_track = music.playback.with(|pb| {
                    pb.as_ref()
                        .filter(|p| p.track_ref == track.track_ref)
                        .cloned()
                });
                let mv_id = resolve_music_video_id(&track, playback_for_track.as_ref());
                let is_current_track = music
                    .current_track()
                    .is_some_and(|c| c.track_ref == track.track_ref);

                Some(view! {
                    <div
                        class="mu-sheet-backdrop"
                        on:pointerdown=move |ev: web_sys::PointerEvent| {
                            let is_self = ev.target() == ev.current_target();
                            backdrop_pressed.set_value(is_self);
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
                            class="mu-sheet-dialog mu-credits-dialog"
                            role="dialog"
                            aria-modal="true"
                            aria-labelledby="mu-credits-dialog-title"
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
                                <h2 id="mu-credits-dialog-title" class="mu-sheet-title">
                                    {move || match active_tab.get() {
                                        CreditsTab::Credits => "Song Credits",
                                        CreditsTab::Info => "Song Info",
                                    }}
                                </h2>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn"
                                    data-variant="ghost"
                                    aria-label="Close song credits"
                                    on:click=move |_| close()
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </header>

                            <div class="mu-credits-hero">
                                <MusicArtwork
                                    art=track.art.clone()
                                    alt=title.clone()
                                    size=68
                                    shape=MusicArtworkShape::Square
                                />
                                <div class="mu-credits-hero-meta">
                                    <div class="mu-credits-track-title">
                                        <span>{title.clone()}</span>
                                        {track.explicit.then(|| view! { <ExplicitBadge /> })}
                                    </div>
                                    <div class="mu-credits-track-artist">{artist_text.clone()}</div>
                                    {album_ref.as_ref().map(|alb| view! {
                                        <div class="mu-credits-track-album">{alb.name.clone()}</div>
                                    })}
                                </div>
                            </div>

                            <div class="mu-sheet-tabs" role="tablist" aria-label="Song details">
                                <button
                                    type="button"
                                    role="tab"
                                    class="mu-sheet-tab"
                                    aria-selected=move || (active_tab.get() == CreditsTab::Credits).to_string()
                                    data-active=move || (active_tab.get() == CreditsTab::Credits).to_string()
                                    on:click=move |_| active_tab.set(CreditsTab::Credits)
                                >
                                    "Credits"
                                </button>
                                <button
                                    type="button"
                                    role="tab"
                                    class="mu-sheet-tab"
                                    aria-selected=move || (active_tab.get() == CreditsTab::Info).to_string()
                                    data-active=move || (active_tab.get() == CreditsTab::Info).to_string()
                                    on:click=move |_| active_tab.set(CreditsTab::Info)
                                >
                                    "Song Info"
                                </button>
                            </div>

                            <div class="mu-sheet-body">
                                {move || match active_tab.get() {
                                    CreditsTab::Credits => match fetch_state.get() {
                                        CreditsFetchState::Idle | CreditsFetchState::Loading => view! {
                                            <div class="mu-credits-loading" role="status" aria-label="Loading credits">
                                                <span class="mu-lyrics-skel mu-lyrics-skel--md" aria-hidden="true"></span>
                                                <span class="mu-lyrics-skel mu-lyrics-skel--lg" aria-hidden="true"></span>
                                                <span class="mu-lyrics-skel mu-lyrics-skel--sm" aria-hidden="true"></span>
                                            </div>
                                        }.into_any(),
                                        CreditsFetchState::Error(msg) => view! {
                                            <div class="mu-credits-empty" role="alert">
                                                <Icon name=IconName::TriangleAlert class="af-icon--lg" />
                                                <p class="mu-credits-empty-title">"Could not load the credits"</p>
                                                <p class="mu-credits-empty-hint">{msg}</p>
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--sm"
                                                    on:click=move |_| reload_nonce.update(|n| *n = n.wrapping_add(1))
                                                >
                                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                    <span>"Try Again"</span>
                                                </button>
                                            </div>
                                        }.into_any(),
                                        CreditsFetchState::Ready(credits) => {
                                            if credits.sections.is_empty() && credits.label.is_none() {
                                                view! {
                                                    <div class="mu-credits-empty">
                                                        <Icon name=IconName::Info class="af-icon--lg" />
                                                        <p class="mu-credits-empty-title">"No credits for this song"</p>
                                                        <p class="mu-credits-empty-hint">
                                                            "Song Info shows its album, year and length."
                                                        </p>
                                                    </div>
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <dl class="mu-credits-dl">
                                                        {credits
                                                            .sections
                                                            .into_iter()
                                                            .filter(|s| !s.names.is_empty())
                                                            .map(|sec| {
                                                                let joined = sec.names.join(", ");
                                                                view! {
                                                                    <div class="mu-credits-row">
                                                                        <dt class="mu-credits-role">{sec.role}</dt>
                                                                        <dd class="mu-credits-names">{joined}</dd>
                                                                    </div>
                                                                }
                                                            })
                                                            .collect_view()}
                                                        {credits.label.map(|lbl| view! {
                                                            <div class="mu-credits-row">
                                                                <dt class="mu-credits-role">"Label"</dt>
                                                                <dd class="mu-credits-names">{lbl}</dd>
                                                            </div>
                                                        })}
                                                    </dl>
                                                }.into_any()
                                            }
                                        }
                                    },
                                    CreditsTab::Info => {
                                        let loudness = playback_for_track
                                            .as_ref()
                                            .and_then(|pb| format_loudness_centi_db(pb.loudness_centi_db));
                                        let mime = playback_for_track.as_ref().map(|pb| pb.mime.clone());
                                        let is_vid_audio = playback_for_track.as_ref().is_some_and(|pb| pb.is_video_audio);
                                        let cached = playback_for_track.as_ref().is_some_and(|pb| pb.cached);
                                        view! {
                                            <dl class="mu-credits-dl">
                                                <div class="mu-credits-row">
                                                    <dt class="mu-credits-role">"Title"</dt>
                                                    <dd class="mu-credits-names">{title.clone()}</dd>
                                                </div>
                                                <div class="mu-credits-row">
                                                    <dt class="mu-credits-role">"Artist"</dt>
                                                    <dd class="mu-credits-names">{artist_text.clone()}</dd>
                                                </div>
                                                {album_ref.as_ref().map(|alb| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"Album"</dt>
                                                        <dd class="mu-credits-names">{alb.name.clone()}</dd>
                                                    </div>
                                                })}
                                                {track.genre.clone().map(|g| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"Genre"</dt>
                                                        <dd class="mu-credits-names">{g}</dd>
                                                    </div>
                                                })}
                                                {track.composer.clone().map(|c| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"Composer"</dt>
                                                        <dd class="mu-credits-names">{c}</dd>
                                                    </div>
                                                })}
                                                {track.year.map(|y| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"Year"</dt>
                                                        <dd class="mu-credits-names">{y.to_string()}</dd>
                                                    </div>
                                                })}
                                                {disc_track.clone().map(|dt| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"On the album"</dt>
                                                        <dd class="mu-credits-names">{dt}</dd>
                                                    </div>
                                                })}
                                                {dur.clone().map(|d| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"Length"</dt>
                                                        <dd class="mu-credits-names">{d}</dd>
                                                    </div>
                                                })}
                                                <div class="mu-credits-row">
                                                    <dt class="mu-credits-role">"Plays"</dt>
                                                    <dd class="mu-credits-names">
                                                        {match track.plays_text.as_deref() {
                                                            Some(pt) if !pt.is_empty() => format!("{} ({pt})", track.play_count),
                                                            _ => track.play_count.to_string(),
                                                        }}
                                                    </dd>
                                                </div>
                                                <div class="mu-credits-row">
                                                    <dt class="mu-credits-role">"Library"</dt>
                                                    <dd class="mu-credits-names">
                                                        {if track.state.unavailable {
                                                            "Unavailable"
                                                        } else if track.state.in_library {
                                                            if track.state.favorite {
                                                                "In Library · Favorite"
                                                            } else {
                                                                "In Library"
                                                            }
                                                        } else if track.state.favorite {
                                                            "Favorite"
                                                        } else {
                                                            "Not in your library"
                                                        }}
                                                    </dd>
                                                </div>
                                                {mime.map(|m| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"Audio"</dt>
                                                        <dd class="mu-credits-names">
                                                            {if cached {
                                                                format!("{} · Saved on the server", audio_format_label(&m))
                                                            } else if is_vid_audio {
                                                                format!("{} · From the music video", audio_format_label(&m))
                                                            } else {
                                                                audio_format_label(&m)
                                                            }}
                                                        </dd>
                                                    </div>
                                                })}
                                                {loudness.map(|l| view! {
                                                    <div class="mu-credits-row">
                                                        <dt class="mu-credits-role">"Loudness"</dt>
                                                        <dd class="mu-credits-names">{l}</dd>
                                                    </div>
                                                })}
                                            </dl>
                                        }.into_any()
                                    }
                                }}
                            </div>

                            <footer class="mu-sheet-footer mu-credits-footer">
                                {album_id_footer.map(|aid| {
                                    view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| {
                                                if let Some(a) = app {
                                                    navigate_from_music_sheet(
                                                        &a,
                                                        &format!("/music/album/{}", encode_uri_component(&aid)),
                                                    );
                                                } else {
                                                    close();
                                                    music.close_now_playing();
                                                }
                                            }
                                        >
                                            <Icon name=IconName::Disc3 class="af-icon--sm" />
                                            <span>"Go to Album"</span>
                                        </button>
                                    }
                                })}

                                {artists.iter().find_map(|ar| ar.id.clone()).map(|art_id| {
                                    view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| {
                                                if let Some(a) = app {
                                                    navigate_from_music_sheet(
                                                        &a,
                                                        &format!("/music/artist/{}", encode_uri_component(&art_id)),
                                                    );
                                                } else {
                                                    close();
                                                    music.close_now_playing();
                                                }
                                            }
                                        >
                                            <Icon name=IconName::Mic2 class="af-icon--sm" />
                                            <span>"Go to Artist"</span>
                                        </button>
                                    }
                                })}

                                {mv_id.map(|vid| {
                                    view! {
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| {
                                                let start = if is_current_track {
                                                    handoff_video_start_secs(
                                                        music.position_ms.get_untracked(),
                                                        music.duration_ms.get_untracked(),
                                                    )
                                                } else {
                                                    None
                                                };
                                                switch_to_music_video(&vid, start);
                                            }
                                        >
                                            <Icon name=IconName::Video class="af-icon--sm" />
                                            <span>"Switch to Music Video"</span>
                                        </button>
                                    }
                                })}

                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    on:click=move |_| {
                                        if let Some(a) = app {
                                            navigate_from_music_sheet(
                                                &a,
                                                &format!("/music/track/{}", encode_uri_component(&track_ref)),
                                            );
                                        } else {
                                            close();
                                            music.close_now_playing();
                                        }
                                    }
                                >
                                    <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                    <span>"Song Page"</span>
                                </button>
                            </footer>
                        </div>
                    </div>
                })
            }}
        </Show>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_formats_have_everyday_names() {
        assert_eq!(audio_format_label("audio/webm; codecs=\"opus\""), "Opus");
        assert_eq!(audio_format_label("audio/mp4; codecs=\"mp4a.40.2\""), "AAC");
        assert_eq!(audio_format_label("audio/mpeg"), "MP3");
        assert_eq!(audio_format_label("audio/x-new"), "audio/x-new");
    }

    #[test]
    fn video_handoff_start_position_is_sensible_at_edges_and_midtrack() {
        // Near start -> begin from 0 (None).
        assert_eq!(handoff_video_start_secs(0, 180_000), None);
        assert_eq!(handoff_video_start_secs(2_999, 180_000), None);

        // Mid-song -> current elapsed second.
        assert_eq!(handoff_video_start_secs(42_800, 180_000), Some(42));

        // Near end (< 5s remaining) -> restart from 0 (None).
        assert_eq!(handoff_video_start_secs(176_000, 180_000), None);
        assert_eq!(handoff_video_start_secs(180_000, 180_000), None);
    }

    #[test]
    fn resolves_music_video_id_from_track_then_matching_playback() {
        let mut trk = MusicTrack {
            track_ref: "trk_001".to_string(),
            title: "Test".to_string(),
            ..Default::default()
        };
        let pb = MusicPlayback {
            track_ref: "trk_001".to_string(),
            video_id: "atv12345678".to_string(),
            music_video_id: Some("omv87654321".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_music_video_id(&trk, Some(&pb)).as_deref(),
            Some("omv87654321")
        );

        // Mismatched playback track_ref is ignored.
        let other_pb = MusicPlayback {
            track_ref: "trk_999".to_string(),
            music_video_id: Some("wrongVid123".to_string()),
            ..Default::default()
        };
        assert_eq!(resolve_music_video_id(&trk, Some(&other_pb)), None);

        // Track's own music_video_id takes precedence.
        trk.music_video_id = Some("ownMv123456".to_string());
        assert_eq!(
            resolve_music_video_id(&trk, Some(&pb)).as_deref(),
            Some("ownMv123456")
        );
    }

    #[test]
    fn formats_disc_track_and_loudness_cleanly() {
        assert_eq!(
            format_disc_track(Some(1), Some(4)).as_deref(),
            Some("Track 4")
        );
        assert_eq!(
            format_disc_track(Some(2), Some(4)).as_deref(),
            Some("Disc 2 · Track 4")
        );
        assert_eq!(format_disc_track(None, None), None);

        assert_eq!(
            format_loudness_centi_db(Some(-1450)).as_deref(),
            Some("-14.5 dB")
        );
        assert_eq!(
            format_loudness_centi_db(Some(-50)).as_deref(),
            Some("-0.5 dB")
        );
        assert_eq!(
            format_loudness_centi_db(Some(120)).as_deref(),
            Some("1.2 dB")
        );
    }
}
