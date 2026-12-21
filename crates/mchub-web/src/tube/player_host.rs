//! Persistent YouTube player dock.
//!
//! `<TubePlayerHost />` is mounted once per authenticated session and owns exactly ONE
//! `<video playsinline>` and ONE `<audio>` element. Switching between `Off`, `Theater` and
//! `Mini` only changes classes: the elements are never recreated or moved, so playback,
//! Picture-in-Picture and the Shaka attachment survive every navigation.
//!
//! The ONE Shaka player is attached lazily on the first video. DASH (`mpd_url`) is preferred,
//! then HLS, then the progressive URL; captions are side-loaded as native `TextTrack`s.
//! Audio-only mode switches to the progressive m4a on the `<audio>` element.

use std::rc::Rc;

use gloo_events::EventListener;
use leptos::ev;
use leptos::prelude::*;
use mchub_models::{
    SponsorSubmitRequest, TubeAudioTrackOption, TubeStoryboardSpec, TubeWatchResponse,
    SPONSORBLOCK_CATEGORIES,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlMediaElement, HtmlVideoElement};

use crate::api::{copy_to_clipboard, event_within};
use crate::components::Callout;
use crate::dialog::{collect_focusables, trap_tab_in_element};
use crate::icons::{Icon, IconName};
use crate::tube::bridge::{
    self, quality_ladder, ShakaCallbacks, ShakaPlayer, ShakaVariantInfo, TubeMediaSession,
    TubeMediaSessionHandlers,
};
use crate::tube::routing::TUBE_BASE_PATH;
use crate::tube::sponsorblock::category_label;
use crate::tube::state::{
    audio_track_menu_label, fmt_clock, full_label_text, preferred_audio_track, preferred_caption,
    provide_tube_context, tube_ctx, ShakaSlot, TubeLoadState, TubeMediaTarget, TubePlayerMode,
    TubeUiContext, PLAYBACK_RATES,
};
use crate::AppContext;

/// Most caption tracks side-loaded per video (preferred + manual tracks win).
const MAX_CAPTION_TRACKS: usize = 24;
/// Controls hide after this long without pointer movement while playing.
const CONTROLS_IDLE_MS: u32 = 3_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TubeSettingsView {
    Root,
    Speed,
    Quality,
    Audio,
}

impl TubeSettingsView {
    fn aria_label(self) -> &'static str {
        match self {
            Self::Root => "Settings",
            Self::Speed => "Playback speed",
            Self::Quality => "Quality",
            Self::Audio => "Audio track",
        }
    }

    fn root_row_selector(self) -> Option<&'static str> {
        match self {
            Self::Root => None,
            Self::Speed => Some("[data-tube-submenu='speed']"),
            Self::Quality => Some("[data-tube-submenu='quality']"),
            Self::Audio => Some("[data-tube-submenu='audio']"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayerMenu {
    Captions,
    Settings(TubeSettingsView),
}

impl PlayerMenu {
    fn matches_anchor(self, anchor: Self) -> bool {
        matches!(
            (self, anchor),
            (Self::Captions, Self::Captions) | (Self::Settings(_), Self::Settings(_))
        )
    }

    /// Next menu state on Escape: submenus return to Settings root; root and Captions close.
    fn escape_next(self) -> Option<Self> {
        match self {
            Self::Settings(
                TubeSettingsView::Speed | TubeSettingsView::Quality | TubeSettingsView::Audio,
            ) => Some(Self::Settings(TubeSettingsView::Root)),
            Self::Captions | Self::Settings(TubeSettingsView::Root) => None,
        }
    }
}

fn speed_value_label(rate: f64) -> String {
    if (rate - 1.0).abs() < 0.001 {
        "Normal".to_string()
    } else {
        format!("{rate}×")
    }
}

fn quality_value_label(abr_auto: bool, active_quality: Option<&str>) -> String {
    let current = active_quality.map(str::trim).filter(|q| !q.is_empty());
    if abr_auto {
        match current {
            Some(q) => format!("Auto ({q})"),
            None => "Auto".to_string(),
        }
    } else {
        match current {
            Some(q) => q.to_string(),
            None => "Auto".to_string(),
        }
    }
}

fn quality_option_label(variant: &ShakaVariantInfo) -> String {
    let codec = variant.codec_family();
    if codec.is_empty() {
        variant.quality_label()
    } else {
        format!("{} · {codec}", variant.quality_label())
    }
}

fn audio_track_value_label(
    tracks: &[TubeAudioTrackOption],
    active_id: Option<&str>,
    pref_lang: Option<&str>,
    fallback_lang: Option<&str>,
) -> String {
    let active_track = active_id
        .and_then(|id| tracks.iter().find(|t| t.id == id))
        .or_else(|| preferred_audio_track(tracks, pref_lang));
    if let Some(track) = active_track {
        return audio_track_menu_label(track);
    }
    fallback_lang
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "English".to_string())
}

fn settings_button_label(party_active: bool) -> &'static str {
    if party_active {
        "Settings (watch party active)"
    } else {
        "Settings"
    }
}

/// Keyboard shortcuts (YouTube-compatible).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TubeShortcut {
    TogglePlay,
    SeekBy(f64),
    Fullscreen,
    Mute,
    Captions,
    Slower,
    Faster,
    /// Seek to `n * 10%` (`0`–`9`).
    Percent(u8),
    /// `i`: toggle the mini player.
    Mini,
    /// `t`: toggle the wide (theater) layout.
    Wide,
}

pub(crate) fn shortcut_for(key: &str) -> Option<TubeShortcut> {
    Some(match key {
        "k" | "K" | " " | "Spacebar" => TubeShortcut::TogglePlay,
        "j" | "J" => TubeShortcut::SeekBy(-10.0),
        "l" | "L" => TubeShortcut::SeekBy(10.0),
        "ArrowLeft" => TubeShortcut::SeekBy(-5.0),
        "ArrowRight" => TubeShortcut::SeekBy(5.0),
        "f" | "F" => TubeShortcut::Fullscreen,
        "m" | "M" => TubeShortcut::Mute,
        "c" | "C" => TubeShortcut::Captions,
        "<" => TubeShortcut::Slower,
        ">" => TubeShortcut::Faster,
        "i" | "I" => TubeShortcut::Mini,
        "t" | "T" => TubeShortcut::Wide,
        d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
            TubeShortcut::Percent(d.as_bytes()[0] - b'0')
        }
        _ => return None,
    })
}

/// Sprite-sheet frame for `secs`: `(sheet_url, background_x_px, background_y_px)`.
pub(crate) fn storyboard_frame(spec: &TubeStoryboardSpec, secs: f64) -> Option<(String, i64, i64)> {
    let per_sheet = u64::from(spec.cols) * u64::from(spec.rows);
    if per_sheet == 0
        || spec.sheet_urls.is_empty()
        || !spec.interval_secs.is_finite()
        || spec.interval_secs <= 0.0
        || !secs.is_finite()
    {
        return None;
    }
    let index = (secs.max(0.0) / spec.interval_secs).floor() as u64;
    let sheet = (index / per_sheet) as usize;
    let url = spec
        .sheet_urls
        .get(sheet)
        .or_else(|| spec.sheet_urls.last())?
        .clone();
    let within = if sheet < spec.sheet_urls.len() {
        index % per_sheet
    } else {
        per_sheet - 1
    };
    let col = within % u64::from(spec.cols);
    let row = within / u64::from(spec.cols);
    Some((
        url,
        -((col * u64::from(spec.frame_width)) as i64),
        -((row * u64::from(spec.frame_height)) as i64),
    ))
}

fn css_url(url: &str) -> String {
    let escaped = url.replace('\\', "\\\\").replace('"', "\\\"");
    format!("url(\"{escaped}\")")
}

fn is_editable_target(ev: &web_sys::Event) -> bool {
    let Some(el) = ev
        .target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
    else {
        return false;
    };
    let tag = el.tag_name().to_ascii_uppercase();
    matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT")
        || el
            .closest("[contenteditable]:not([contenteditable='false'])")
            .ok()
            .flatten()
            .is_some()
}

fn is_activatable_target(ev: &web_sys::Event) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        .and_then(|el| {
            el.closest("button, a[href], [role='button']")
                .ok()
                .flatten()
        })
        .is_some()
}

fn any_modal_open() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector(r#"[aria-modal="true"]"#).ok().flatten())
        .is_some()
}

fn buffered_end_at(media: &HtmlMediaElement) -> Option<f64> {
    let ranges = media.buffered();
    let t = media.current_time();
    (0..ranges.length()).find_map(|i| {
        let (start, end) = (ranges.start(i).ok()?, ranges.end(i).ok()?);
        (t >= start - 0.5 && t <= end + 0.5).then_some(end)
    })
}

// ---------------------------------------------------------------------------
// Media loading
// ---------------------------------------------------------------------------

/// Attaches the session's ONE Shaka player (first call only); `None` = native playback.
async fn ensure_shaka(tube: TubeUiContext, video: &HtmlVideoElement) -> Option<Rc<ShakaPlayer>> {
    loop {
        let state = tube.shaka.try_with_value(|slot| match slot {
            ShakaSlot::Unattached => 0u8,
            ShakaSlot::Attaching => 1,
            ShakaSlot::Ready(_) => 2,
            ShakaSlot::Unavailable => 3,
        })?;
        match state {
            0 => break,
            1 => gloo_timers::future::TimeoutFuture::new(50).await,
            2 => return tube.shaka_player(),
            _ => return None,
        }
    }
    tube.shaka.set_value(ShakaSlot::Attaching);
    if !bridge::bridge_version_matches() {
        tube.shaka.set_value(ShakaSlot::Unavailable);
        return None;
    }
    let callbacks = ShakaCallbacks {
        on_error: Box::new(move |err| {
            let ready = tube
                .load_state
                .try_with_untracked(|s| *s == TubeLoadState::Ready)
                .unwrap_or(false);
            if err.is_critical() && ready {
                tube.on_media_error(format!(
                    "Playback stopped (Shaka {}): {}",
                    err.code, err.detail
                ));
            }
        }),
        on_buffering: Box::new(move |buffering| tube.on_buffering(buffering)),
        on_variant_changed: Box::new(move |variant| {
            tube.sync_active_audio_from_variant(variant.as_ref());
            let _ = tube.active_variant.try_set(variant);
            if let Some(player) = tube.shaka_player() {
                let _ = tube.variants.try_set(player.variants());
            }
        }),
        on_expired: Box::new(move |_reason| tube.reload_stream()),
    };
    match ShakaPlayer::attach(video, callbacks).await {
        Ok(player) => {
            let player = Rc::new(player);
            let _ = tube
                .shaka
                .try_update_value(|slot| *slot = ShakaSlot::Ready(Rc::clone(&player)));
            Some(player)
        }
        Err(err) => {
            web_sys::console::warn_1(
                &format!("Shaka unavailable, using native playback: {err}").into(),
            );
            let _ = tube
                .shaka
                .try_update_value(|slot| *slot = ShakaSlot::Unavailable);
            None
        }
    }
}

fn can_play_native_hls(video: &HtmlVideoElement) -> bool {
    !video
        .can_play_type("application/vnd.apple.mpegurl")
        .is_empty()
}

fn non_empty(url: &Option<String>) -> Option<String> {
    url.as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
}

fn install_media_session(tube: TubeUiContext, bundle: &TubeWatchResponse) {
    let dearrow = tube
        .prefs
        .with_untracked(|e| (e.prefs.dearrow.titles, e.prefs.dearrow.thumbnails));
    let title = match (&bundle.video.dearrow_title, dearrow.0) {
        (Some(t), true) if !t.trim().is_empty() => t.clone(),
        _ => bundle.video.title.clone(),
    };
    let artwork = match (&bundle.video.dearrow_thumbnail_url, dearrow.1) {
        (Some(u), true) if !u.trim().is_empty() => u.clone(),
        _ => bundle.video.thumbnail_url.clone(),
    };
    let handlers = TubeMediaSessionHandlers {
        on_play: Box::new(move || tube.play()),
        on_pause: Box::new(move || tube.pause()),
        on_seek_backward: Box::new(move |offset| tube.seek_by(-offset.max(1.0))),
        on_seek_forward: Box::new(move |offset| tube.seek_by(offset.max(1.0))),
        on_prev: Some(Box::new(move || tube.prev())),
        on_next: Some(Box::new(move || tube.next())),
        on_seek_to: Box::new(move |secs| tube.seek_to(secs)),
    };
    tube.install_media_session(TubeMediaSession::install(
        &title,
        &bundle.video.channel_name,
        &artwork,
        handlers,
    ));
}

/// Loads the current bundle into the right element for `epoch` (bails out once superseded).
async fn load_media(tube: TubeUiContext, epoch: u64) {
    let stale = move || tube.media_epoch.try_get_untracked() != Some(epoch);
    let Some(bundle) = tube.watch.try_get_untracked().flatten() else {
        return;
    };
    let (Some(video), Some(audio)) = (tube.video_element(), tube.audio_element()) else {
        return;
    };
    let (start, autoplay) = tube.take_load_plan();
    let audio_only = tube.device_prefs.with_untracked(|p| p.audio_only);
    tube.variants.set(Vec::new());
    tube.active_variant.set(None);
    tube.abr_auto.set(true);
    tube.caption_lang.set(None);
    tube.audio_lang.set(None);
    tube.audio_track_id.set(None);

    if audio_only {
        if let Some(url) = non_empty(&bundle.audio_only_url) {
            match tube.shaka_player() {
                Some(shaka) => shaka.unload().await,
                None => {
                    let _ = video.pause();
                    let _ = video.remove_attribute("src");
                    video.load();
                }
            }
            if stale() {
                return;
            }
            tube.target.set(TubeMediaTarget::Audio);
            audio.set_src(&url);
            if start > 0.0 {
                audio.set_current_time(start);
            }
            tube.apply_device_prefs_to_media();
            install_media_session(tube, &bundle);
            tube.mark_ready();
            if autoplay {
                tube.media_play();
            }
            return;
        }
        tube.toast(
            "info",
            "Audio-only isn't available for this video, so it plays as video.",
        );
    }

    let _ = audio.pause();
    if audio.has_attribute("src") {
        let _ = audio.remove_attribute("src");
        audio.load();
    }
    tube.target.set(TubeMediaTarget::Video);
    let shaka = ensure_shaka(tube, &video).await;
    if stale() {
        return;
    }
    let max_height = tube.effective_max_height();
    let (codec, audio_lang) = tube
        .prefs
        .with_untracked(|e| (e.prefs.codec, e.prefs.audio_lang.clone()));
    let desired_audio = preferred_audio_track(&bundle.audio_tracks, audio_lang.as_deref()).cloned();
    let shaka_audio_lang = desired_audio
        .as_ref()
        .map(|t| t.lang.as_str())
        .or_else(|| audio_lang.as_deref().filter(|l| !l.trim().is_empty()));
    let shaka_audio_label = desired_audio.as_ref().map(|t| t.label.as_str());
    let candidates: Vec<String> = [
        non_empty(&bundle.mpd_url),
        non_empty(&bundle.hls_url),
        non_empty(&bundle.progressive_url),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut via_shaka = false;
    let mut last_error: Option<String> = None;
    if let Some(player) = shaka.as_ref() {
        for url in &candidates {
            match player
                .load(
                    url,
                    start,
                    max_height,
                    codec,
                    shaka_audio_lang,
                    shaka_audio_label,
                )
                .await
            {
                Ok(()) => {
                    via_shaka = true;
                    break;
                }
                Err(err) => last_error = Some(err),
            }
            if stale() {
                return;
            }
        }
    }
    if stale() {
        return;
    }
    let mut loaded = via_shaka;
    if !loaded {
        let native = non_empty(&bundle.hls_url)
            .filter(|_| can_play_native_hls(&video))
            .or_else(|| non_empty(&bundle.progressive_url));
        if let Some(url) = native {
            if let Some(player) = shaka.as_ref() {
                player.unload().await;
                if stale() {
                    return;
                }
            }
            video.set_src(&url);
            if start > 0.0 {
                video.set_current_time(start);
            }
            loaded = true;
        }
    }
    if !loaded {
        tube.on_media_error(
            last_error.unwrap_or_else(|| "No playable stream was found for this video.".into()),
        );
        return;
    }
    tube.apply_device_prefs_to_media();
    install_media_session(tube, &bundle);
    tube.mark_ready();
    if autoplay {
        tube.media_play();
    }

    let seed_demo_variants = || {
        if bundle.client_used == "demo" && !bundle.qualities.is_empty() {
            let demo_variants: Vec<ShakaVariantInfo> = bundle
                .qualities
                .iter()
                .enumerate()
                .map(|(idx, q)| ShakaVariantInfo {
                    id: (idx as u32) + 1,
                    width: (u32::from(q.height) * 16) / 9,
                    height: u32::from(q.height),
                    frame_rate: f64::from(q.fps),
                    video_codec: q.codec.clone(),
                    audio_codec: "mp4a.40.2".to_string(),
                    bandwidth: f64::from(q.height) * 4_000.0,
                    language: "en".to_string(),
                    label: "English".to_string(),
                    audio_roles: vec!["main".to_string()],
                    active: q.height == 360,
                })
                .collect();
            let active = demo_variants
                .iter()
                .find(|v| v.height == 360)
                .or_else(|| demo_variants.last())
                .cloned();
            tube.active_variant.set(active);
            tube.variants.set(demo_variants);
        }
    };

    let Some(player) = shaka.filter(|_| via_shaka) else {
        seed_demo_variants();
        if let Some(track) = desired_audio {
            tube.audio_track_id.set(Some(track.id));
            tube.audio_lang.set(Some(track.lang));
        }
        return;
    };
    let variants = player.variants();
    let active_variant = variants.iter().find(|v| v.active).cloned();
    if variants.iter().any(|v| !v.is_audio_only()) {
        tube.variants.set(variants);
    } else {
        seed_demo_variants();
    }
    if active_variant.is_some() {
        tube.sync_active_audio_from_variant(active_variant.as_ref());
        tube.active_variant.set(active_variant);
    }
    if tube.audio_track_id.with_untracked(Option::is_none) {
        if let Some(track) = desired_audio {
            tube.audio_track_id.set(Some(track.id));
            tube.audio_lang.set(Some(track.lang));
        } else if let Some(lang) = audio_lang.filter(|l| !l.trim().is_empty()) {
            tube.audio_lang.set(Some(lang));
        }
    }
    let prefs = tube.prefs.with_untracked(|e| e.prefs.clone());
    let preferred = preferred_caption(&bundle.captions, &prefs).cloned();
    // DASH manifests already declare `<AdaptationSet contentType="text">` tracks; only
    // side-load VTT tracks when Shaka has none (e.g. HLS or progressive playback).
    if player.text_tracks().is_empty() {
        let mut tracks: Vec<_> = bundle
            .captions
            .iter()
            .filter(|c| prefs.captions_allow_auto || !c.is_auto)
            .cloned()
            .collect();
        tracks.sort_by_key(|c| {
            (
                preferred
                    .as_ref()
                    .map(|p| p.vtt_url != c.vtt_url)
                    .unwrap_or(true),
                c.is_auto,
            )
        });
        tracks.truncate(MAX_CAPTION_TRACKS);
        for track in &tracks {
            let label = if track.is_auto {
                format!("{} (auto-generated)", track.label)
            } else {
                track.label.clone()
            };
            player
                .add_text_track(&track.vtt_url, &track.lang, &label)
                .await;
            if stale() {
                return;
            }
        }
    }
    let pick = preferred.map(|c| c.lang);
    player.select_text_track(pick.as_deref());
    tube.caption_lang.set(pick);
}

// ---------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------

fn media_event<E: AsRef<web_sys::Event>>(
    tube: TubeUiContext,
    target: TubeMediaTarget,
    f: fn(TubeUiContext, &HtmlMediaElement),
) -> impl Fn(E) + 'static {
    move |ev: E| {
        if !tube.is_active(target) {
            return;
        }
        if let Some(media) = ev
            .as_ref()
            .target()
            .and_then(|t| t.dyn_into::<HtmlMediaElement>().ok())
        {
            f(tube, &media);
        }
    }
}

fn on_duration(tube: TubeUiContext, media: &HtmlMediaElement) {
    tube.on_duration(media.duration());
}

fn on_progress(tube: TubeUiContext, media: &HtmlMediaElement) {
    if let Some(end) = buffered_end_at(media) {
        tube.on_buffered(end);
    }
}

fn on_media_error(tube: TubeUiContext, media: &HtmlMediaElement) {
    let native =
        tube.shaka_player().is_none() || tube.target.get_untracked() == TubeMediaTarget::Audio;
    if !native || !media.has_attribute("src") {
        return;
    }
    let code = media.error().map(|e| e.code()).unwrap_or(0);
    if code == web_sys::MediaError::MEDIA_ERR_ABORTED {
        return;
    }
    if code == web_sys::MediaError::MEDIA_ERR_NETWORK
        || code == web_sys::MediaError::MEDIA_ERR_SRC_NOT_SUPPORTED
    {
        // Expired googlevideo URLs surface as network / unsupported errors on native playback.
        tube.reload_stream();
    } else {
        tube.on_media_error("This video couldn't be decoded on this device.".to_string());
    }
}

fn toggle_fullscreen(tube: TubeUiContext, host: Option<web_sys::HtmlElement>) {
    let in_fullscreen = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.fullscreen_element())
        .is_some();
    if in_fullscreen || tube.fullscreen.get_untracked() {
        spawn_local(async move {
            bridge::exit_fullscreen().await;
        });
        return;
    }
    let Some(video) = tube.video_element() else {
        return;
    };
    spawn_local(async move {
        bridge::enter_fullscreen(host.as_ref(), &video).await;
    });
}

fn toggle_pip(tube: TubeUiContext) {
    let Some(video) = tube.video_element() else {
        return;
    };
    spawn_local(async move {
        if bridge::is_in_pip() {
            bridge::exit_video_pip().await;
        } else if !bridge::request_video_pip(&video).await {
            tube.toast("info", "Picture-in-Picture isn't available here.");
        }
        let _ = tube.in_pip.try_set(bridge::is_in_pip());
    });
}

#[allow(clippy::too_many_lines)]
fn handle_shortcut(
    tube: TubeUiContext,
    menu: RwSignal<Option<PlayerMenu>>,
    host: Option<web_sys::HtmlElement>,
    ev: &web_sys::KeyboardEvent,
) {
    let mode = tube.mode.get_untracked();
    if mode == TubePlayerMode::Off || tube.video_id.with_untracked(Option::is_none) {
        return;
    }
    if ev.default_prevented()
        || ev.ctrl_key()
        || ev.meta_key()
        || ev.alt_key()
        || ev.is_composing()
        || any_modal_open()
    {
        return;
    }
    if ev.key() == "Escape" {
        if let Some(current) = menu.get_untracked() {
            ev.prevent_default();
            if !ev.repeat() {
                let next = current.escape_next();
                let return_trigger = next
                    .is_none()
                    .then(|| {
                        web_sys::window()
                            .and_then(|w| w.document())
                            .and_then(|d| d.active_element())
                            .and_then(|el| el.closest("[data-tube-menu]").ok().flatten())
                            .and_then(|wrap| wrap.query_selector(":scope > button").ok().flatten())
                            .and_then(|btn| btn.dyn_into::<web_sys::HtmlElement>().ok())
                    })
                    .flatten();
                menu.set(next);
                if let Some(btn) = return_trigger {
                    let _ = btn.focus();
                }
            }
            return;
        }
        if tube.queue_open.get_untracked() || tube.party_open.get_untracked() {
            tube.queue_open.set(false);
            tube.party_open.set(false);
            ev.prevent_default();
            return;
        }
    }
    if is_editable_target(ev) {
        return;
    }
    if mode == TubePlayerMode::Mini && !event_within(ev, ".mh-tube-host") {
        return;
    }
    let key = ev.key();
    let Some(shortcut) = shortcut_for(&key) else {
        return;
    };
    if key == " " && is_activatable_target(ev) {
        return;
    }
    match shortcut {
        TubeShortcut::TogglePlay => tube.toggle_play(),
        TubeShortcut::SeekBy(delta) => tube.seek_by(delta),
        TubeShortcut::Fullscreen => toggle_fullscreen(tube, host),
        TubeShortcut::Mute => tube.toggle_mute(),
        TubeShortcut::Captions => tube.toggle_captions(),
        TubeShortcut::Slower => tube.step_rate(false),
        TubeShortcut::Faster => tube.step_rate(true),
        TubeShortcut::Percent(n) => tube.seek_fraction(f64::from(n) / 10.0),
        TubeShortcut::Mini => {
            if mode == TubePlayerMode::Theater {
                tube.minimize();
            } else {
                tube.expand();
            }
        }
        TubeShortcut::Wide => {
            if mode != TubePlayerMode::Theater {
                return;
            }
            let wide = tube.device_prefs.with_untracked(|p| p.theater_mode);
            tube.set_wide(!wide);
        }
    }
    ev.prevent_default();
}

#[component]
pub fn TubePlayerHost() -> impl IntoView {
    let tube = tube_ctx().unwrap_or_else(provide_tube_context);
    let app = use_context::<AppContext>();
    let host_ref = NodeRef::<leptos::html::Div>::new();
    let video_ref = NodeRef::<leptos::html::Video>::new();
    let audio_ref = NodeRef::<leptos::html::Audio>::new();
    let menu = RwSignal::new(None::<PlayerMenu>);
    let idle = RwSignal::new(false);
    let idle_timer = StoredValue::new_local(None::<gloo_timers::callback::Timeout>);
    let element_listeners = StoredValue::new_local(Vec::<EventListener>::new());

    // Load Tube preferences once the session permits YouTube access (avoids 403/503 noise
    // for users without access, and loads automatically if access is granted live).
    if let Some(app) = app {
        Effect::new(move |_| {
            let allowed = app
                .session
                .with(|s| s.as_ref().is_some_and(|s| s.tube.enabled && s.tube.allowed));
            if allowed {
                tube.ensure_prefs_loaded();
            }
        });
    }

    // Bind the persistent elements exactly once.
    Effect::new(move |bound: Option<bool>| {
        if bound == Some(true) {
            return true;
        }
        let (Some(video), Some(audio)) = (video_ref.get(), audio_ref.get()) else {
            return false;
        };
        let mut listeners = Vec::new();
        for name in [
            "enterpictureinpicture",
            "leavepictureinpicture",
            "webkitpresentationmodechanged",
        ] {
            listeners.push(EventListener::new(&video, name, move |_| {
                let _ = tube.in_pip.try_set(bridge::is_in_pip());
            }));
        }
        element_listeners.set_value(listeners);
        tube.bind_elements(video, audio);
        true
    });

    // Theater on watch pages, Mini elsewhere while a video is loaded, Off otherwise.
    if let Some(app) = app {
        Effect::new(move |_| {
            let path = app.path.get();
            tube.video_id.track();
            tube.sync_mode_with_path(&path);
        });
    }

    // (Re)load media whenever the context asks for it.
    Effect::new(move |_| {
        let epoch = tube.media_epoch.get();
        if epoch > 0 {
            spawn_local(load_media(tube, epoch));
        }
    });

    // Seekbar markers follow SponsorBlock prefs and the real duration.
    Effect::new(move |_| {
        tube.prefs.with(|e| e.prefs.sponsorblock.clone());
        tube.duration.track();
        tube.refresh_sb_markers();
    });

    // Reflect wide (theater) preference & menus closing when the mode changes.
    Effect::new(move |_| {
        tube.mode.track();
        menu.set(None);
    });

    // Progress beacons when the page is hidden or unloaded; fullscreen tracking.
    let doc_listeners = StoredValue::new_local(Vec::<EventListener>::new());
    if let Some(window) = web_sys::window() {
        let mut listeners = Vec::with_capacity(3);
        if let Some(document) = window.document() {
            let doc = document.clone();
            listeners.push(EventListener::new(
                &document,
                "visibilitychange",
                move |_| {
                    if doc.visibility_state() == web_sys::VisibilityState::Hidden {
                        tube.flush_progress(crate::tube::state::TubeFlushReason::Hidden);
                    }
                },
            ));
            let doc = document.clone();
            listeners.push(EventListener::new(
                &document,
                "fullscreenchange",
                move |_| {
                    let _ = tube.fullscreen.try_set(doc.fullscreen_element().is_some());
                },
            ));
        }
        listeners.push(EventListener::new(&window, "pagehide", move |_| {
            tube.flush_progress(crate::tube::state::TubeFlushReason::Hidden);
        }));
        doc_listeners.set_value(listeners);
    }

    let key_handle = window_event_listener(ev::keydown, move |ev| {
        let host = host_ref
            .get_untracked()
            .map(|el| el.unchecked_into::<web_sys::HtmlElement>());
        handle_shortcut(tube, menu, host, &ev);
    });
    let outside_handle = window_event_listener(ev::pointerdown, move |ev| {
        if menu.try_get_untracked().flatten().is_some() && !event_within(&ev, "[data-tube-menu]") {
            menu.set(None);
        }
    });

    on_cleanup(move || {
        key_handle.remove();
        outside_handle.remove();
        doc_listeners.set_value(Vec::new());
        element_listeners.set_value(Vec::new());
        let _ = idle_timer.try_update_value(|t| *t = None);
        tube.flush_progress(crate::tube::state::TubeFlushReason::Hidden);
        tube.unbind_elements();
        let slot = tube
            .shaka
            .try_update_value(std::mem::take)
            .unwrap_or_default();
        if let ShakaSlot::Ready(player) = slot {
            if let Ok(player) = Rc::try_unwrap(player) {
                spawn_local(player.destroy());
            }
        }
        bridge::clear_tube_media_session();
    });

    let wake_controls = move || {
        set_if_changed_bool(idle, false);
        let timer = gloo_timers::callback::Timeout::new(CONTROLS_IDLE_MS, move || {
            if tube.playing.try_get_untracked().unwrap_or(false)
                && menu.try_get_untracked().flatten().is_none()
            {
                let _ = idle.try_set(true);
            }
        });
        let _ = idle_timer.try_update_value(|t| *t = Some(timer));
    };

    let host_class = move || match tube.mode.get() {
        TubePlayerMode::Off => "mh-tube-host mh-tube-host--off",
        TubePlayerMode::Theater => "mh-tube-host mh-tube-host--theater",
        TubePlayerMode::Mini => "mh-tube-host mh-tube-host--mini",
    };
    let is_off = move || tube.mode.get() == TubePlayerMode::Off;
    let poster = move || {
        tube.watch
            .with(|w| w.as_ref().map(|w| tube.display_thumb(&w.video)))
            .unwrap_or_default()
    };
    let stage_click = move |ev: web_sys::MouseEvent| {
        if event_within(
            &ev,
            "button, a, [data-tube-menu], .mh-tube-sb-toast, .mh-tube-controls, .mh-tube-queue-drawer, .mh-tube-party-panel",
        ) {
            return;
        }
        if tube.mode.get_untracked() == TubePlayerMode::Off {
            return;
        }
        tube.toggle_play();
    };
    let stage_dblclick = move |ev: web_sys::MouseEvent| {
        if event_within(
            &ev,
            "button, a, [data-tube-menu], .mh-tube-controls, .mh-tube-queue-drawer, .mh-tube-party-panel",
        ) {
            return;
        }
        let host = host_ref
            .get_untracked()
            .map(|el| el.unchecked_into::<web_sys::HtmlElement>());
        toggle_fullscreen(tube, host);
    };

    view! {
        <div
            node_ref=host_ref
            class=host_class
            data-ui="v2"
            role="region"
            aria-label="YouTube player"
            aria-hidden=move || is_off().then_some("true")
            inert=is_off
            data-wide=move || tube.device_prefs.with(|p| p.theater_mode).to_string()
            data-audio-only=move || (tube.target.get() == TubeMediaTarget::Audio).to_string()
            data-playing=move || tube.playing.get().to_string()
            data-idle=move || idle.get().to_string()
            data-caption-size=move || tube.device_prefs.with(|p| p.caption_size.clone())
            data-fullscreen=move || tube.fullscreen.get().to_string()
            on:pointermove=move |_| wake_controls()
            on:pointerdown=move |_| wake_controls()
            on:focusin=move |_| wake_controls()
        >
            <div class="mh-tube-player-frame">
                <div class="mh-tube-stage" on:click=stage_click on:dblclick=stage_dblclick>
                    <video
                        node_ref=video_ref
                        class="mh-tube-video"
                        playsinline=true
                        webkit-playsinline="true"
                        preload="metadata"
                        poster=poster
                        on:timeupdate=media_event(tube, TubeMediaTarget::Video, |t, _| t.on_time_update())
                        on:durationchange=media_event(tube, TubeMediaTarget::Video, on_duration)
                        on:loadedmetadata=media_event(tube, TubeMediaTarget::Video, on_duration)
                        on:progress=media_event(tube, TubeMediaTarget::Video, on_progress)
                        on:play=media_event(tube, TubeMediaTarget::Video, |t, _| t.on_play_event())
                        on:playing=media_event(tube, TubeMediaTarget::Video, |t, _| {
                            t.on_buffering(false);
                            t.on_play_event();
                        })
                        on:pause=media_event(tube, TubeMediaTarget::Video, |t, _| t.on_pause_event())
                        on:waiting=media_event(tube, TubeMediaTarget::Video, |t, _| t.on_buffering(true))
                        on:canplay=media_event(tube, TubeMediaTarget::Video, |t, _| t.on_buffering(false))
                        on:seeked=media_event(tube, TubeMediaTarget::Video, |t, _| t.on_seeked())
                        on:ratechange=media_event(tube, TubeMediaTarget::Video, |t, _| t.sb_evaluate(false))
                        on:ended=media_event(tube, TubeMediaTarget::Video, |t, _| t.on_ended())
                        on:error=media_event(tube, TubeMediaTarget::Video, on_media_error)
                    ></video>
                    <audio
                        node_ref=audio_ref
                        preload="none"
                        on:timeupdate=media_event(tube, TubeMediaTarget::Audio, |t, _| t.on_time_update())
                        on:durationchange=media_event(tube, TubeMediaTarget::Audio, on_duration)
                        on:loadedmetadata=media_event(tube, TubeMediaTarget::Audio, on_duration)
                        on:progress=media_event(tube, TubeMediaTarget::Audio, on_progress)
                        on:play=media_event(tube, TubeMediaTarget::Audio, |t, _| t.on_play_event())
                        on:playing=media_event(tube, TubeMediaTarget::Audio, |t, _| {
                            t.on_buffering(false);
                            t.on_play_event();
                        })
                        on:pause=media_event(tube, TubeMediaTarget::Audio, |t, _| t.on_pause_event())
                        on:waiting=media_event(tube, TubeMediaTarget::Audio, |t, _| t.on_buffering(true))
                        on:canplay=media_event(tube, TubeMediaTarget::Audio, |t, _| t.on_buffering(false))
                        on:seeked=media_event(tube, TubeMediaTarget::Audio, |t, _| t.on_seeked())
                        on:ratechange=media_event(tube, TubeMediaTarget::Audio, |t, _| t.sb_evaluate(false))
                        on:ended=media_event(tube, TubeMediaTarget::Audio, |t, _| t.on_ended())
                        on:error=media_event(tube, TubeMediaTarget::Audio, on_media_error)
                    ></audio>
                    <AudioCover tube=tube />
                    <StageStatus tube=tube />
                    <SponsorOverlay tube=tube />
                    <StillWatchingBanner tube=tube />
                </div>
                <Show when=move || tube.queue_open.get() && tube.mode.get() != TubePlayerMode::Off>
                    <div
                        class="mh-tube-sheet-scrim"
                        aria-hidden="true"
                        on:click=move |_| tube.queue_open.set(false)
                    ></div>
                    <QueueDrawer tube=tube />
                </Show>
                <Show when=move || tube.party_open.get() && tube.mode.get() != TubePlayerMode::Off>
                    <div
                        class="mh-tube-sheet-scrim"
                        aria-hidden="true"
                        on:click=move |_| tube.party_open.set(false)
                    ></div>
                    <PartyPanel tube=tube />
                </Show>
                <Show when=move || {
                    tube.mode.get() == TubePlayerMode::Theater || tube.fullscreen.get()
                }>
                    <PlayerControls tube=tube menu=menu host_ref=host_ref />
                </Show>
            </div>
            <Show when=move || {
                tube.mode.get() == TubePlayerMode::Mini && !tube.fullscreen.get()
            }>
                <MiniBar tube=tube />
            </Show>
            <Show when=move || tube.sb_submit_open.get()>
                <SponsorSubmitDialog tube=tube />
            </Show>
        </div>
    }
}

fn set_if_changed_bool(signal: RwSignal<bool>, value: bool) {
    if signal.try_get_untracked() != Some(value) {
        let _ = signal.try_set(value);
    }
}

// ---------------------------------------------------------------------------
// Stage overlays
// ---------------------------------------------------------------------------

#[component]
fn AudioCover(tube: TubeUiContext) -> impl IntoView {
    view! {
        <Show when=move || tube.target.get() == TubeMediaTarget::Audio>
            {move || {
                tube.watch
                    .with(|w| {
                        w.as_ref()
                            .map(|w| {
                                let src = tube.display_thumb(&w.video);
                                let title = tube.display_title(&w.video);
                                let channel = w.video.channel_name.clone();
                                view! {
                                    <div class="mh-tube-audio-cover" aria-hidden="true">
                                        <img src=src alt="" loading="lazy" decoding="async" />
                                        <div class="mh-tube-audio-cover-copy">
                                            <Icon name=IconName::AudioLines />
                                            <span>{title}</span>
                                            <span>{channel}</span>
                                        </div>
                                    </div>
                                }
                            })
                    })
            }}
        </Show>
    }
}

#[component]
fn StageStatus(tube: TubeUiContext) -> impl IntoView {
    move || match tube.load_state.get() {
        TubeLoadState::Fetching | TubeLoadState::Loading => view! {
            <div class="mh-tube-status" role="status">
                <span class="af-v2-chip">"Loading video…"</span>
            </div>
        }
        .into_any(),
        TubeLoadState::Failed(message) => view! {
            <div class="mh-tube-status" role="alert">
                <Callout tone="bad" title="Playback problem" body=message>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        on:click=move |_| tube.reload_stream()
                    >
                        <Icon name=IconName::RefreshCw />
                        "Try again"
                    </button>
                </Callout>
            </div>
        }
        .into_any(),
        _ if tube.buffering.get() => view! {
            <div class="mh-tube-status" role="status">
                <span class="af-v2-chip">"Buffering…"</span>
            </div>
        }
        .into_any(),
        _ => ().into_any(),
    }
}

#[component]
fn SponsorOverlay(tube: TubeUiContext) -> impl IntoView {
    let toast = move || {
        tube.sb_toast.get().map(|toast| {
            let label = category_label(&toast.segment.category);
            let cat = toast.segment.category.clone();
            let cat_swatch = cat.clone();
            let up_uuid = toast.segment.uuid.clone();
            let down_uuid = toast.segment.uuid.clone();
            view! {
                <div class="mh-tube-sb-toast" role="status" data-sb-cat=cat>
                    <span class="mh-tube-sb-swatch" data-sb-cat=cat_swatch aria-hidden="true"></span>
                    <span>{format!("Skipped {}", label.to_ascii_lowercase())}</span>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--xs"
                        on:click=move |_| tube.sb_undo()
                    >
                        <Icon name=IconName::RotateCcw />
                        "Undo"
                    </button>
                    <button
                        type="button"
                        class="af-v2-icon-btn mh-tube-sb-vote"
                        aria-label="Segment was correct (upvote)"
                        title="Segment was correct"
                        on:click=move |_| tube.sb_vote(up_uuid.clone(), true)
                    >
                        <Icon name=IconName::ThumbsUp class="af-icon--sm" />
                    </button>
                    <button
                        type="button"
                        class="af-v2-icon-btn mh-tube-sb-vote"
                        aria-label="Segment was wrong (downvote)"
                        title="Segment was wrong"
                        on:click=move |_| tube.sb_vote(down_uuid.clone(), false)
                    >
                        <Icon name=IconName::ThumbsDown class="af-icon--sm" />
                    </button>
                    <button
                        type="button"
                        class="af-v2-icon-btn"
                        aria-label="Dismiss"
                        on:click=move |_| tube.dismiss_sb_toast()
                    >
                        <Icon name=IconName::X class="af-icon--sm" />
                    </button>
                </div>
            }
        })
    };
    let prompt = move || {
        tube.sb_prompt.get().map(|segment| {
            let label = category_label(&segment.category);
            let cat = segment.category.clone();
            view! {
                <button
                    type="button"
                    class="mh-tube-sb-prompt"
                    data-sb-cat=cat
                    on:click=move |_| tube.sb_skip_prompt()
                >
                    <Icon name=IconName::FastForward />
                    {format!("Skip {}", label.to_ascii_lowercase())}
                </button>
            }
        })
    };
    view! {
        <div class="mh-tube-sb-layer" aria-live="polite">
            {toast}
            {prompt}
            <div class="mh-tube-sb-chips">
                <SponsorChips tube=tube />
            </div>
        </div>
    }
}

#[component]
fn StillWatchingBanner(tube: TubeUiContext) -> impl IntoView {
    view! {
        <Show when=move || tube.still_watching.get()>
            <div class="mh-tube-still-watching" role="alertdialog" aria-label="Still watching?">
                <Callout
                    tone="info"
                    title="Still watching?"
                    body="Playback paused after several videos in a row."
                >
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                        on:click=move |_| tube.confirm_still_watching()
                    >
                        <Icon name=IconName::Play />
                        "Yes, keep watching"
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        on:click=move |_| tube.dismiss_still_watching()
                    >
                        "Not now"
                    </button>
                </Callout>
            </div>
        </Show>
    }
}

/// "Paid promotion" chips and "Jump to highlight" (rendered in the controls row).
#[component]
fn SponsorChips(tube: TubeUiContext) -> impl IntoView {
    let labels = move || {
        tube.sb_full_labels
            .get()
            .into_iter()
            .map(|seg| {
                let text = full_label_text(&seg.category);
                view! {
                    <span class="af-v2-chip af-v2-chip--sm" data-tone="warn" data-sb-cat=seg.category>
                        {text}
                    </span>
                }
            })
            .collect_view()
    };
    let highlight = move || {
        tube.sb_highlight.get().map(|seg| {
            let at = fmt_clock(seg.start_secs);
            view! {
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--xs"
                    data-sb-cat="poi_highlight"
                    title=format!("Jump to highlight ({at})")
                    on:click=move |_| tube.sb_jump_highlight()
                >
                    <Icon name=IconName::Star />
                    "Jump to highlight"
                </button>
            }
        })
    };
    view! {
        {labels}
        {highlight}
    }
}

// ---------------------------------------------------------------------------
// Seekbar
// ---------------------------------------------------------------------------

#[component]
fn SeekBar(tube: TubeUiContext) -> impl IntoView {
    let track_ref = NodeRef::<leptos::html::Div>::new();
    let hover = RwSignal::new(None::<f64>);
    let dragging = RwSignal::new(false);

    let fraction_at = move |client_x: i32| -> Option<f64> {
        let el = track_ref.get_untracked()?;
        let rect = el.get_bounding_client_rect();
        (rect.width() > 0.0)
            .then(|| ((f64::from(client_x) - rect.left()) / rect.width()).clamp(0.0, 1.0))
    };
    let pct = move |secs: f64| {
        let d = tube.duration.get();
        if d.is_finite() && d > 0.0 {
            (secs / d * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    };
    let shown_pct = move || match (dragging.get(), hover.get()) {
        (true, Some(f)) => f * 100.0,
        _ => pct(tube.current_time.get()),
    };
    let chapters = move || {
        let d = tube.duration.get();
        tube.watch.with(|w| {
            w.as_ref()
                .map(|w| {
                    w.chapters
                        .iter()
                        .filter(|c| c.start_secs > 0.5 && d > 0.0)
                        .map(|c| (c.start_secs / d * 100.0).clamp(0.0, 100.0))
                        .collect::<Vec<f64>>()
                })
                .unwrap_or_default()
        })
    };
    let preview = move || {
        let fraction = hover.get()?;
        let d = tube.duration.get();
        if !(d.is_finite() && d > 0.0) {
            return None;
        }
        let secs = fraction * d;
        let (frame, chapter) = tube.watch.with(|w| {
            let w = w.as_ref()?;
            let frame = w.storyboard.as_ref().and_then(|spec| {
                storyboard_frame(spec, secs).map(|f| (f, spec.frame_width, spec.frame_height))
            });
            let chapter = w
                .chapters
                .iter()
                .rev()
                .find(|c| c.start_secs <= secs)
                .map(|c| c.title.clone());
            Some((frame, chapter))
        })?;
        let left = format!("{:.3}%", fraction * 100.0);
        let label = match chapter {
            Some(title) if !title.trim().is_empty() => format!("{} · {title}", fmt_clock(secs)),
            _ => fmt_clock(secs),
        };
        Some(view! {
            <div class="mh-tube-storyboard" style:left=left aria-hidden="true">
                {frame
                    .map(|((url, x, y), w, h)| {
                        view! {
                            <div
                                class="mh-tube-storyboard-frame"
                                style:width=format!("{w}px")
                                style:height=format!("{h}px")
                                style:background-image=css_url(&url)
                                style:background-position=format!("{x}px {y}px")
                            ></div>
                        }
                    })}
                <span class="mh-tube-storyboard-time">{label}</span>
            </div>
        })
    };

    view! {
        <div
            class="mh-tube-seek"
            role="slider"
            tabindex="0"
            data-dragging=move || dragging.get().to_string()
            aria-label="Seek"
            aria-valuemin="0"
            aria-valuemax=move || tube.duration.get().max(0.0).floor().to_string()
            aria-valuenow=move || tube.current_time.get().max(0.0).floor().to_string()
            aria-valuetext=move || {
                format!(
                    "{} of {}",
                    fmt_clock(tube.current_time.get()),
                    fmt_clock(tube.duration.get()),
                )
            }
            on:pointerdown=move |ev: web_sys::PointerEvent| {
                if ev.button() != 0 {
                    return;
                }
                if let Some(el) = ev.current_target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) {
                    let _ = el.set_pointer_capture(ev.pointer_id());
                }
                dragging.set(true);
                hover.set(fraction_at(ev.client_x()));
                tube.touch();
            }
            on:pointermove=move |ev: web_sys::PointerEvent| hover.set(fraction_at(ev.client_x()))
            on:pointerup=move |ev: web_sys::PointerEvent| {
                if dragging.get_untracked() {
                    dragging.set(false);
                    if let Some(f) = fraction_at(ev.client_x()) {
                        tube.seek_fraction(f);
                    }
                }
            }
            on:pointercancel=move |_| {
                dragging.set(false);
                hover.set(None);
            }
            on:pointerleave=move |_| {
                if !dragging.get_untracked() {
                    hover.set(None);
                }
            }
            on:keydown=move |ev: web_sys::KeyboardEvent| match ev.key().as_str() {
                "Home" => {
                    ev.prevent_default();
                    tube.seek_to(0.0);
                }
                "End" => {
                    ev.prevent_default();
                    tube.seek_fraction(0.995);
                }
                _ => {}
            }
        >
            <div class="mh-tube-seek-track" node_ref=track_ref>
                <div
                    class="mh-tube-seek-buf"
                    style:width=move || format!("{:.3}%", pct(tube.buffered_end.get()))
                ></div>
                <div class="mh-tube-seek-fill" style:width=move || format!("{:.3}%", shown_pct())></div>
                <For
                    each=move || tube.sb_markers.get()
                    key=|m| (
                        m.uuid.clone(),
                        m.action,
                        m.left_pct.to_bits(),
                        m.width_pct.to_bits(),
                    )
                    children=move |m| {
                        let title = format!(
                            "{} · {}",
                            m.label,
                            if m.width_pct > 0.0 { "segment" } else { "highlight" },
                        );
                        let action = format!("{:?}", m.action).to_ascii_lowercase();
                        view! {
                            <div
                                class="mh-tube-seek-sb"
                                data-sb-cat=m.category.clone()
                                data-sb-action=action
                                data-sb-point=(m.width_pct <= 0.0).to_string()
                                title=title
                                style:left=format!("{:.3}%", m.left_pct)
                                style:width=format!("{:.3}%", m.width_pct)
                            ></div>
                        }
                    }
                />
                {move || {
                    chapters()
                        .into_iter()
                        .map(|left| {
                            view! {
                                <div
                                    class="mh-tube-seek-chapter"
                                    style:left=format!("{left:.3}%")
                                ></div>
                            }
                        })
                        .collect_view()
                }}
                <div class="mh-tube-seek-thumb" style:left=move || format!("{:.3}%", shown_pct())></div>
            </div>
            {preview}
        </div>
    }
}

// ---------------------------------------------------------------------------
// Controls
// ---------------------------------------------------------------------------

#[component]
fn MenuButton(
    menu: RwSignal<Option<PlayerMenu>>,
    which: PlayerMenu,
    icon: IconName,
    #[prop(into)] label: Signal<String>,
    #[prop(optional, into)] popover_label: Option<Signal<String>>,
    #[prop(into)] disabled: Signal<bool>,
    #[prop(optional)] active_dot: Option<Signal<bool>>,
    #[prop(optional)] popover_ref: Option<NodeRef<leptos::html::Div>>,
    children: ChildrenFn,
) -> impl IntoView {
    let open = move || menu.get().is_some_and(|m| m.matches_anchor(which));
    let popover_aria = move || popover_label.map_or_else(|| label.get(), |l| l.get());
    let popover_node = popover_ref.unwrap_or_default();
    let tube_opt = use_context::<TubeUiContext>();
    view! {
        <div class="mh-tube-menu" data-tube-menu>
            <button
                type="button"
                class="af-v2-icon-btn mh-tube-has-dot"
                aria-haspopup="menu"
                aria-expanded=move || open().to_string()
                aria-label=move || label.get()
                title=move || label.get()
                disabled=move || disabled.get()
                on:click=move |_| {
                    let opening = !menu
                        .get_untracked()
                        .is_some_and(|m| m.matches_anchor(which));
                    if opening {
                        if let Some(t) = tube_opt {
                            t.queue_open.set(false);
                            t.party_open.set(false);
                        }
                    }
                    menu.set(if opening { Some(which) } else { None });
                }
            >
                <Icon name=icon />
                {active_dot.map(|dot| {
                    view! {
                        <Show when=move || dot.get()>
                            <span class="mh-tube-live-dot mh-tube-live-dot--compact" aria-hidden="true"></span>
                        </Show>
                    }
                })}
            </button>
            <Show when=open>
                <div
                    class="mh-tube-sheet-scrim"
                    aria-hidden="true"
                    on:click=move |_| menu.set(None)
                ></div>
                <div
                    node_ref=popover_node
                    class="mh-popover"
                    role="menu"
                    aria-label=popover_aria
                >
                    {children()}
                </div>
            </Show>
        </div>
    }
}

#[component]
fn MenuNavItem(
    label: &'static str,
    icon: IconName,
    submenu_key: &'static str,
    #[prop(into)] value: Signal<String>,
    on_open: Callback<()>,
    #[prop(optional)] disabled: Option<Signal<bool>>,
) -> impl IntoView {
    let is_disabled = move || disabled.is_some_and(|d| d.get());
    view! {
        <button
            type="button"
            class="mh-menu-item mh-tube-menu-nav"
            role="menuitem"
            aria-haspopup="menu"
            data-tube-submenu=submenu_key
            disabled=is_disabled
            on:click=move |_| {
                if !is_disabled() {
                    on_open.run(());
                }
            }
        >
            <span class="mh-tube-menu-item-label">
                <Icon name=icon class="af-icon--sm" />
                <span>{label}</span>
            </span>
            <span class="mh-tube-menu-val">
                <span class="mh-tube-menu-val-text">{move || value.get()}</span>
                <Icon name=IconName::ChevronRight class="af-icon--sm" />
            </span>
        </button>
    }
}

#[component]
fn SubmenuHeader(title: &'static str, on_back: Callback<()>) -> impl IntoView {
    view! {
        <button
            type="button"
            class="mh-menu-item mh-tube-menu-back"
            role="menuitem"
            data-tube-submenu-back="true"
            aria-label=format!("Back to Settings from {title}")
            on:click=move |_| on_back.run(())
        >
            <Icon name=IconName::ChevronLeft class="af-icon--sm" />
            <span>{title}</span>
        </button>
        <div class="mh-tube-menu-sep" role="separator"></div>
    }
}

#[component]
fn MenuItem(
    #[prop(into)] label: String,
    #[prop(into)] checked: Signal<bool>,
    on_select: Callback<()>,
    menu: RwSignal<Option<PlayerMenu>>,
    #[prop(optional)] icon: Option<IconName>,
    #[prop(optional)] extra_class: &'static str,
    #[prop(default = "menuitemradio")] role: &'static str,
    #[prop(optional)] disabled: Option<Signal<bool>>,
) -> impl IntoView {
    let class = if extra_class.is_empty() {
        "mh-menu-item".to_string()
    } else {
        format!("mh-menu-item {extra_class}")
    };
    let is_checkable = role != "menuitem";
    let is_disabled = move || disabled.is_some_and(|d| d.get());
    view! {
        <button
            type="button"
            class=class
            role=role
            disabled=is_disabled
            aria-checked=move || is_checkable.then(|| checked.get().to_string())
            on:click=move |_| {
                if !is_disabled() {
                    on_select.run(());
                    menu.set(None);
                }
            }
        >
            <span class="mh-tube-menu-item-label">
                {icon.map(|ic| view! { <Icon name=ic class="af-icon--sm" /> })}
                <span>{label}</span>
            </span>
            <Show when=move || checked.get()>
                <Icon name=IconName::Check class="af-icon--sm" />
            </Show>
        </button>
    }
}

#[component]
fn PlayerControls(
    tube: TubeUiContext,
    menu: RwSignal<Option<PlayerMenu>>,
    host_ref: NodeRef<leptos::html::Div>,
) -> impl IntoView {
    let playing = move || tube.playing.get();
    let muted = move || tube.device_prefs.with(|p| p.muted) || tube.sb_muting.get();
    let volume_icon = move || {
        let (muted_pref, volume) = tube.device_prefs.with(|p| (p.muted, p.volume));
        if muted_pref || volume <= 0.0 {
            IconName::VolumeX
        } else if volume < 0.5 {
            IconName::Volume1
        } else {
            IconName::Volume2
        }
    };
    let audio_only_target = move || tube.target.get() == TubeMediaTarget::Audio;
    let has_captions = move || {
        tube.watch
            .with(|w| w.as_ref().is_some_and(|w| !w.captions.is_empty()))
    };
    let has_audio_tracks = move || {
        tube.watch
            .with(|w| w.as_ref().is_some_and(|w| w.audio_tracks.len() > 1))
    };
    let has_video_variants = move || {
        !audio_only_target() && tube.variants.with(|v| v.iter().any(|v| !v.is_audio_only()))
    };
    let ladder = move || quality_ladder(&tube.variants.get());
    let settings_popover_ref = NodeRef::<leptos::html::Div>::new();
    let focus_timer = StoredValue::new_local(None::<gloo_timers::callback::Timeout>);
    on_cleanup(move || {
        let _ = focus_timer.try_update_value(|t| *t = None);
    });
    // Move focus to the back button on drill-in, and return focus to the opening root row on Back.
    Effect::new(move |prev: Option<Option<PlayerMenu>>| {
        let cur = menu.get();
        let prev = prev.flatten();
        let focus_target: Option<(&'static str, bool)> = match (prev, cur) {
            (
                Some(PlayerMenu::Settings(TubeSettingsView::Root)),
                Some(PlayerMenu::Settings(
                    TubeSettingsView::Speed | TubeSettingsView::Quality | TubeSettingsView::Audio,
                )),
            ) => Some(("[data-tube-submenu-back]", true)),
            (
                Some(PlayerMenu::Settings(from)),
                Some(PlayerMenu::Settings(TubeSettingsView::Root)),
            ) if from != TubeSettingsView::Root => from.root_row_selector().map(|s| (s, false)),
            _ => None,
        };
        if let Some((selector, scroll_top)) = focus_target {
            let timer = gloo_timers::callback::Timeout::new(0, move || {
                if let Some(pop) = settings_popover_ref.try_get_untracked().flatten() {
                    if scroll_top {
                        pop.set_scroll_top(0);
                    }
                    let target = pop
                        .query_selector(selector)
                        .ok()
                        .flatten()
                        .filter(|el| !el.has_attribute("disabled"))
                        .or_else(|| {
                            pop.query_selector(
                                "[role='menuitem']:not(:disabled), [role='menuitemcheckbox']:not(:disabled)",
                            )
                            .ok()
                            .flatten()
                        });
                    if let Some(html) =
                        target.and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
                    {
                        let _ = html.focus();
                    }
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else {
            let _ = focus_timer.try_update_value(|t| *t = None);
        }
        cur
    });
    // Step back to Settings root if an open Quality/Audio submenu becomes unavailable mid-session.
    Effect::new(move |_| match menu.get() {
        Some(PlayerMenu::Settings(TubeSettingsView::Quality)) if !has_video_variants() => {
            menu.set(Some(PlayerMenu::Settings(TubeSettingsView::Root)));
        }
        Some(PlayerMenu::Settings(TubeSettingsView::Audio)) if !has_audio_tracks() => {
            menu.set(Some(PlayerMenu::Settings(TubeSettingsView::Root)));
        }
        _ => {}
    });
    let fullscreen = move |_| {
        let host = host_ref
            .get_untracked()
            .map(|el| el.unchecked_into::<web_sys::HtmlElement>());
        toggle_fullscreen(tube, host);
    };
    let speed_value =
        Signal::derive(move || speed_value_label(tube.device_prefs.with(|p| p.playback_rate)));
    let quality_value = Signal::derive(move || {
        let current = tube.active_variant.get().map(|v| v.quality_label());
        quality_value_label(tube.abr_auto.get(), current.as_deref())
    });
    let audio_value = Signal::derive(move || {
        let active_id = tube.audio_track_id.get();
        let pref_lang = tube.prefs.with(|e| e.prefs.audio_lang.clone());
        let fallback_lang = tube.audio_lang.get();
        tube.watch.with(|w| {
            let tracks = w.as_ref().map(|w| w.audio_tracks.as_slice()).unwrap_or(&[]);
            audio_track_value_label(
                tracks,
                active_id.as_deref(),
                pref_lang.as_deref(),
                fallback_lang.as_deref(),
            )
        })
    });
    let settings_view = move || match menu.get() {
        Some(PlayerMenu::Settings(view)) => view,
        _ => TubeSettingsView::Root,
    };
    let settings_popover_label = Signal::derive(move || settings_view().aria_label().to_string());
    let back_to_root = Callback::new(move |()| {
        menu.set(Some(PlayerMenu::Settings(TubeSettingsView::Root)));
    });

    view! {
        <div class="mh-tube-controls">
            <SeekBar tube=tube />
            <div class="mh-tube-controls-row">
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl--desktop"
                    aria-label="Previous"
                    title="Previous"
                    on:click=move |_| tube.prev()
                >
                    <Icon name=IconName::SkipBack />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl-play"
                    aria-label=move || if playing() { "Pause (k)" } else { "Play (k)" }
                    title=move || if playing() { "Pause (k)" } else { "Play (k)" }
                    on:click=move |_| tube.toggle_play()
                >
                    {move || {
                        if playing() {
                            view! { <Icon name=IconName::Pause /> }
                        } else {
                            view! { <Icon name=IconName::Play /> }
                        }
                    }}
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl--desktop"
                    aria-label="Next"
                    title="Next"
                    disabled=move || !tube.has_next()
                    on:click=move |_| tube.next()
                >
                    <Icon name=IconName::SkipForward />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl--wide"
                    aria-label="Back 10 seconds (j)"
                    title="Back 10 seconds (j)"
                    on:click=move |_| tube.seek_by(-10.0)
                >
                    <Icon name=IconName::RotateCcw />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl--wide"
                    aria-label="Forward 10 seconds (l)"
                    title="Forward 10 seconds (l)"
                    on:click=move |_| tube.seek_by(10.0)
                >
                    <Icon name=IconName::RotateCw />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl--tablet"
                    aria-label=move || if muted() { "Unmute (m)" } else { "Mute (m)" }
                    aria-pressed=move || tube.device_prefs.with(|p| p.muted).to_string()
                    title=move || if muted() { "Unmute (m)" } else { "Mute (m)" }
                    on:click=move |_| tube.toggle_mute()
                >
                    {move || view! { <Icon name=volume_icon() /> }}
                </button>
                <input
                    type="range"
                    class="mh-tube-volume mh-tube-ctrl--tablet"
                    min="0"
                    max="1"
                    step="0.05"
                    aria-label="Volume"
                    prop:value=move || {
                        let (m, v) = tube.device_prefs.with(|p| (p.muted, p.volume));
                        if m { "0".to_string() } else { format!("{v:.2}") }
                    }
                    on:input=move |ev| {
                        if let Ok(v) = event_target_value(&ev).parse::<f64>() {
                            tube.set_volume(v);
                        }
                    }
                />
                <span
                    class="mh-tube-time"
                    aria-live="off"
                    data-long=move || (tube.duration.get() >= 3600.0).to_string()
                >
                    {move || {
                        let live = tube.watch.with(|w| w.as_ref().is_some_and(|w| w.is_live));
                        if live {
                            view! { <span class="mh-tube-time-cur">"LIVE"</span> }.into_any()
                        } else {
                            let cur = fmt_clock(tube.current_time.get());
                            let dur = fmt_clock(tube.duration.get());
                            view! {
                                <span class="mh-tube-time-cur">{cur}</span>
                                <span class="mh-tube-time-dur">{format!(" / {dur}")}</span>
                            }
                            .into_any()
                        }
                    }}
                </span>
                <span class="mh-tube-controls-spacer"></span>
                <MenuButton
                    menu=menu
                    which=PlayerMenu::Captions
                    icon=IconName::Captions
                    label=Signal::derive(move || {
                        match tube.caption_lang.get() {
                            Some(lang) => format!("Captions: {lang} (c)"),
                            None => "Captions: off (c)".to_string(),
                        }
                    })
                    disabled=Signal::derive(move || !has_captions() || audio_only_target())
                >
                    <MenuItem
                        label="Off"
                        checked=Signal::derive(move || tube.caption_lang.get().is_none())
                        on_select=Callback::new(move |_| tube.select_caption(None))
                        menu=menu
                    />
                    {move || {
                        tube.watch
                            .with(|w| w.as_ref().map(|w| w.captions.clone()).unwrap_or_default())
                            .into_iter()
                            .map(|c| {
                                let lang = c.lang.clone();
                                let lang_for_check = c.lang.clone();
                                let label = if c.is_auto {
                                    format!("{} (auto)", c.label)
                                } else {
                                    c.label.clone()
                                };
                                view! {
                                    <MenuItem
                                        label=label
                                        checked=Signal::derive(move || {
                                            tube.caption_lang.get().as_deref() == Some(lang_for_check.as_str())
                                        })
                                        on_select=Callback::new(move |_| tube.select_caption(Some(lang.clone())))
                                        menu=menu
                                    />
                                }
                            })
                            .collect_view()
                    }}
                </MenuButton>
                <MenuButton
                    menu=menu
                    which=PlayerMenu::Settings(TubeSettingsView::Root)
                    icon=IconName::Settings
                    label=Signal::derive(move || {
                        settings_button_label(tube.party.with(Option::is_some)).to_string()
                    })
                    popover_label=settings_popover_label
                    disabled=Signal::derive(|| false)
                    active_dot=Signal::derive(move || tube.party.with(Option::is_some))
                    popover_ref=settings_popover_ref
                >
                    {move || match settings_view() {
                        TubeSettingsView::Root => view! {
                            <MenuNavItem
                                label="Playback speed"
                                icon=IconName::Gauge
                                submenu_key="speed"
                                value=speed_value
                                on_open=Callback::new(move |()| {
                                    menu.set(Some(PlayerMenu::Settings(TubeSettingsView::Speed)));
                                })
                            />
                            <Show when=has_video_variants>
                                <MenuNavItem
                                    label="Quality"
                                    icon=IconName::SlidersHorizontal
                                    submenu_key="quality"
                                    value=quality_value
                                    disabled=Signal::derive(audio_only_target)
                                    on_open=Callback::new(move |()| {
                                        menu.set(Some(PlayerMenu::Settings(TubeSettingsView::Quality)));
                                    })
                                />
                            </Show>
                            <Show when=has_audio_tracks>
                                <MenuNavItem
                                    label="Audio track"
                                    icon=IconName::Globe
                                    submenu_key="audio"
                                    value=audio_value
                                    disabled=Signal::derive(audio_only_target)
                                    on_open=Callback::new(move |()| {
                                        menu.set(Some(PlayerMenu::Settings(TubeSettingsView::Audio)));
                                    })
                                />
                            </Show>
                            <div class="mh-tube-menu-sep" role="separator"></div>
                            <MenuItem
                                label="Audio only"
                                icon=IconName::AudioLines
                                role="menuitemcheckbox"
                                checked=Signal::derive(move || tube.device_prefs.with(|p| p.audio_only))
                                on_select=Callback::new(move |_| {
                                    let next = !tube.device_prefs.with_untracked(|p| p.audio_only);
                                    tube.set_audio_only(next);
                                })
                                menu=menu
                            />
                            <MenuItem
                                label="Picture-in-Picture"
                                icon=IconName::PictureInPicture2
                                role="menuitemcheckbox"
                                checked=Signal::derive(move || tube.in_pip.get())
                                on_select=Callback::new(move |_| toggle_pip(tube))
                                menu=menu
                            />
                            <MenuItem
                                label="Watch party"
                                icon=IconName::Users
                                role="menuitemcheckbox"
                                checked=Signal::derive(move || tube.party_open.get())
                                on_select=Callback::new(move |_| {
                                    tube.queue_open.set(false);
                                    tube.party_open.update(|o| *o = !*o);
                                })
                                menu=menu
                            />
                            <MenuItem
                                label="Up next queue"
                                icon=IconName::ListVideo
                                extra_class="mh-tube-menu-mobile-only"
                                role="menuitemcheckbox"
                                checked=Signal::derive(move || tube.queue_open.get())
                                on_select=Callback::new(move |_| {
                                    tube.party_open.set(false);
                                    tube.queue_open.update(|o| *o = !*o);
                                })
                                menu=menu
                            />
                            <MenuItem
                                label="Wide player"
                                icon=IconName::RectangleHorizontal
                                extra_class="mh-tube-menu-wide-only"
                                role="menuitemcheckbox"
                                checked=Signal::derive(move || tube.device_prefs.with(|p| p.theater_mode))
                                on_select=Callback::new(move |_| {
                                    let wide = tube.device_prefs.with_untracked(|p| p.theater_mode);
                                    tube.set_wide(!wide);
                                })
                                menu=menu
                            />
                            <div class="mh-tube-menu-sep mh-tube-menu-tablet-only" role="separator"></div>
                            <MenuItem
                                label="Previous video"
                                icon=IconName::SkipBack
                                extra_class="mh-tube-menu-tablet-only"
                                role="menuitem"
                                checked=Signal::derive(|| false)
                                on_select=Callback::new(move |_| tube.prev())
                                menu=menu
                            />
                            <MenuItem
                                label="Next video"
                                icon=IconName::SkipForward
                                extra_class="mh-tube-menu-tablet-only"
                                role="menuitem"
                                checked=Signal::derive(|| false)
                                disabled=Signal::derive(move || !tube.has_next())
                                on_select=Callback::new(move |_| tube.next())
                                menu=menu
                            />
                            <div class="mh-tube-menu-sep" role="separator"></div>
                            <MenuItem
                                label="Submit SponsorBlock segment"
                                icon=IconName::Flag
                                role="menuitem"
                                checked=Signal::derive(|| false)
                                on_select=Callback::new(move |_| {
                                    tube.pause();
                                    tube.sb_submit_open.set(true);
                                })
                                menu=menu
                            />
                        }
                        .into_any(),
                        TubeSettingsView::Speed => view! {
                            <SubmenuHeader title="Playback speed" on_back=back_to_root />
                            {PLAYBACK_RATES
                                .iter()
                                .map(|rate| {
                                    let rate = *rate;
                                    let label = speed_value_label(rate);
                                    view! {
                                        <MenuItem
                                            label=label
                                            checked=Signal::derive(move || {
                                                (tube.device_prefs.with(|p| p.playback_rate) - rate).abs() < 0.001
                                            })
                                            on_select=Callback::new(move |_| tube.set_rate(rate))
                                            menu=menu
                                        />
                                    }
                                })
                                .collect_view()}
                        }
                        .into_any(),
                        TubeSettingsView::Quality => view! {
                            <SubmenuHeader title="Quality" on_back=back_to_root />
                            <MenuItem
                                label="Auto"
                                checked=Signal::derive(move || tube.abr_auto.get())
                                on_select=Callback::new(move |_| tube.select_quality(None))
                                menu=menu
                            />
                            {move || {
                                ladder()
                                    .into_iter()
                                    .map(|v| {
                                        let id = v.id;
                                        let label = quality_option_label(&v);
                                        let (h, fps) = (v.height, v.high_frame_rate());
                                        view! {
                                            <MenuItem
                                                label=label
                                                checked=Signal::derive(move || {
                                                    !tube.abr_auto.get()
                                                        && tube
                                                            .active_variant
                                                            .get()
                                                            .is_some_and(|a| a.height == h && a.high_frame_rate() == fps)
                                                })
                                                on_select=Callback::new(move |_| tube.select_quality(Some(id)))
                                                menu=menu
                                            />
                                        }
                                    })
                                    .collect_view()
                            }}
                        }
                        .into_any(),
                        TubeSettingsView::Audio => view! {
                            <SubmenuHeader title="Audio track" on_back=back_to_root />
                            {move || {
                                let tracks = tube.watch
                                    .with(|w| w.as_ref().map(|w| w.audio_tracks.clone()).unwrap_or_default());
                                let pref_lang = tube.prefs.with(|e| e.prefs.audio_lang.clone());
                                let default_id = preferred_audio_track(&tracks, pref_lang.as_deref())
                                    .map(|t| t.id.clone());
                                tracks
                                    .into_iter()
                                    .map(|t| {
                                        let id_for_check = t.id.clone();
                                        let default_id = default_id.clone();
                                        let label = audio_track_menu_label(&t);
                                        let track_for_select = t.clone();
                                        view! {
                                            <MenuItem
                                                label=label
                                                checked=Signal::derive(move || {
                                                    match tube.audio_track_id.get() {
                                                        Some(cur) => cur == id_for_check,
                                                        None => default_id.as_deref() == Some(id_for_check.as_str()),
                                                    }
                                                })
                                                on_select=Callback::new(move |_| tube.select_audio_track(track_for_select.clone()))
                                                menu=menu
                                            />
                                        }
                                    })
                                    .collect_view()
                            }}
                        }
                        .into_any(),
                    }}
                </MenuButton>
                <span class="mh-tube-ctrl-sep mh-tube-ctrl--desktop" aria-hidden="true"></span>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl--tablet"
                    aria-pressed=move || tube.queue_open.get().to_string()
                    aria-label=move || {
                        format!("Up next queue ({})", tube.queue.with(|q| q.len()))
                    }
                    title="Up next"
                    on:click=move |_| {
                        menu.set(None);
                        tube.party_open.set(false);
                        tube.queue_open.update(|o| *o = !*o);
                    }
                >
                    <Icon name=IconName::ListVideo />
                </button>
                <Show when=move || tube.party.with(Option::is_some)>
                    <span class="mh-tube-ctrl-sep mh-tube-ctrl--desktop" aria-hidden="true"></span>
                    <button
                        type="button"
                        class="af-v2-icon-btn mh-tube-ctrl--desktop mh-tube-has-dot"
                        aria-pressed=move || tube.party_open.get().to_string()
                        aria-label=move || {
                            tube.party
                                .with(|p| p.as_ref().map(|r| format!("Watch party {}", r.code)))
                                .unwrap_or_else(|| "Watch party".to_string())
                        }
                        title="Watch party"
                        data-active="true"
                        on:click=move |_| {
                            menu.set(None);
                            tube.queue_open.set(false);
                            tube.party_open.update(|o| *o = !*o);
                        }
                    >
                        <Icon name=IconName::Users />
                        <span class="mh-tube-live-dot" aria-hidden="true"></span>
                    </button>
                </Show>
                <span class="mh-tube-ctrl-sep mh-tube-ctrl--desktop" aria-hidden="true"></span>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl--desktop"
                    aria-pressed=move || tube.device_prefs.with(|p| p.theater_mode).to_string()
                    aria-label="Wide player (t)"
                    title="Wide player (t)"
                    on:click=move |_| {
                        let wide = tube.device_prefs.with_untracked(|p| p.theater_mode);
                        tube.set_wide(!wide);
                    }
                >
                    <Icon name=IconName::RectangleHorizontal />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-ctrl-mini"
                    aria-label="Mini player (i)"
                    title="Mini player (i)"
                    on:click=move |_| tube.minimize()
                >
                    <Icon name=IconName::PictureInPicture />
                </button>
                <button
                    type="button"
                    class="af-v2-icon-btn"
                    aria-label=move || {
                        if tube.fullscreen.get() { "Exit full screen (f)" } else { "Full screen (f)" }
                    }
                    title=move || {
                        if tube.fullscreen.get() { "Exit full screen (f)" } else { "Full screen (f)" }
                    }
                    on:click=fullscreen
                >
                    {move || {
                        if tube.fullscreen.get() {
                            view! { <Icon name=IconName::Minimize /> }
                        } else {
                            view! { <Icon name=IconName::Maximize /> }
                        }
                    }}
                </button>
            </div>
        </div>
    }
}

// ---------------------------------------------------------------------------
// Mini player bar
// ---------------------------------------------------------------------------

#[component]
fn MiniBar(tube: TubeUiContext) -> impl IntoView {
    let title = move || {
        tube.watch
            .with(|w| w.as_ref().map(|w| tube.display_title(&w.video)))
            .unwrap_or_else(|| "Loading…".to_string())
    };
    let channel = move || {
        tube.watch
            .with(|w| w.as_ref().map(|w| w.video.channel_name.clone()))
            .unwrap_or_default()
    };
    let progress = move || {
        let d = tube.duration.get();
        if d > 0.0 {
            format!(
                "{:.3}%",
                (tube.current_time.get() / d * 100.0).clamp(0.0, 100.0)
            )
        } else {
            "0%".to_string()
        }
    };
    view! {
        <div class="mh-tube-mini-bar">
            <div class="mh-tube-card-progress" aria-hidden="true">
                <div class="mh-tube-card-progress-fill" style:width=progress></div>
            </div>
            <button
                type="button"
                class="mh-tube-mini-copy"
                aria-label="Open the full player"
                on:click=move |_| tube.expand()
            >
                <span class="mh-tube-card-title">{title}</span>
                <span class="mh-tube-card-meta mh-tube-mini-sub">
                    <span>{channel}</span>
                    <Show when=move || tube.party.with(Option::is_some)>
                        <span class="af-v2-chip af-v2-chip--xs" data-tone="accent">"Party"</span>
                    </Show>
                </span>
            </button>
            <button
                type="button"
                class="af-v2-icon-btn"
                aria-label=move || if tube.playing.get() { "Pause" } else { "Play" }
                on:click=move |_| tube.toggle_play()
            >
                {move || {
                    if tube.playing.get() {
                        view! { <Icon name=IconName::Pause /> }
                    } else {
                        view! { <Icon name=IconName::Play /> }
                    }
                }}
            </button>
            <Show when=move || tube.has_next()>
                <button
                    type="button"
                    class="af-v2-icon-btn"
                    aria-label="Next"
                    on:click=move |_| tube.next()
                >
                    <Icon name=IconName::SkipForward />
                </button>
            </Show>
            <button
                type="button"
                class="af-v2-icon-btn mh-tube-mini-expand"
                aria-label="Expand to the watch page"
                title="Expand"
                on:click=move |_| tube.expand()
            >
                <Icon name=IconName::Maximize2 />
            </button>
            <button
                type="button"
                class="af-v2-icon-btn"
                aria-label="Close the player"
                title="Close"
                on:click=move |_| tube.close()
            >
                <Icon name=IconName::X />
            </button>
        </div>
    }
}

// ---------------------------------------------------------------------------
// Queue drawer
// ---------------------------------------------------------------------------

#[component]
fn QueueDrawer(tube: TubeUiContext) -> impl IntoView {
    let rows = move || {
        tube.queue.with(|q| {
            let current = q.current_index();
            q.items()
                .iter()
                .cloned()
                .enumerate()
                .map(|(i, item)| (i, item, Some(i) == current, q.len()))
                .collect::<Vec<_>>()
        })
    };
    view! {
        <aside class="mh-tube-queue-drawer" aria-label="Up next">
            <div class="mh-dialog-head">
                <div class="mh-dialog-head-copy">
                    <h2 class="mh-dialog-title">
                        {move || {
                            let n = tube.queue.with(|q| q.len());
                            if n == 0 {
                                "Up next".to_string()
                            } else {
                                format!("Up next · {n}")
                            }
                        }}
                    </h2>
                </div>
                <Show when=move || !tube.queue.with(|q| q.is_empty())>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--xs"
                        on:click=move |_| tube.queue.update(|q| q.clear())
                    >
                        "Clear"
                    </button>
                </Show>
                <button
                    type="button"
                    class="af-v2-icon-btn"
                    aria-label="Close the queue"
                    on:click=move |_| tube.queue_open.set(false)
                >
                    <Icon name=IconName::X />
                </button>
            </div>
            <Show
                when=move || !tube.queue.with(|q| q.is_empty())
                fallback=|| {
                    view! {
                        <p class="af-v2-hint">
                            "Your queue is empty. Use “Add to queue” on any video."
                        </p>
                    }
                }
            >
                <ol class="mh-tube-list">
                    {move || {
                        rows()
                            .into_iter()
                            .map(|(index, item, current, len)| {
                                let duration = item.duration_secs.map(|d| fmt_clock(d as f64));
                                view! {
                                    <li class="mh-tube-card" aria-current=current.then_some("true")>
                                        <button
                                            type="button"
                                            class="mh-tube-thumb"
                                            aria-label=format!("Play {}", item.title)
                                            on:click=move |_| tube.play_queue_index(index)
                                        >
                                            <img
                                                class="mh-tube-thumb-img"
                                                src=item.thumbnail_url.clone()
                                                alt=""
                                                loading="lazy"
                                                decoding="async"
                                            />
                                            {duration
                                                .map(|d| view! { <span class="mh-tube-duration">{d}</span> })}
                                        </button>
                                        <div class="mh-tube-card-body">
                                            <span class="mh-tube-card-title">{item.title.clone()}</span>
                                            <span class="mh-tube-card-meta">{item.channel_name.clone()}</span>
                                        </div>
                                        <div class="mh-tube-actions">
                                            <button
                                                type="button"
                                                class="af-v2-icon-btn"
                                                aria-label="Move up"
                                                disabled=index == 0
                                                on:click=move |_| {
                                                    tube.queue.update(|q| {
                                                        q.move_item(index, index.saturating_sub(1));
                                                    });
                                                }
                                            >
                                                <Icon name=IconName::ArrowUp />
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-icon-btn"
                                                aria-label="Move down"
                                                disabled={index + 1 >= len}
                                                on:click=move |_| {
                                                    tube.queue.update(|q| {
                                                        q.move_item(index, index + 1);
                                                    });
                                                }
                                            >
                                                <Icon name=IconName::ArrowDown />
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-icon-btn"
                                                aria-label="Remove from queue"
                                                on:click=move |_| {
                                                    tube.queue.update(|q| {
                                                        q.remove(index);
                                                    });
                                                }
                                            >
                                                <Icon name=IconName::Trash2 />
                                            </button>
                                        </div>
                                    </li>
                                }
                            })
                            .collect_view()
                    }}
                </ol>
            </Show>
        </aside>
    }
}

// ---------------------------------------------------------------------------
// Watch Party panel
// ---------------------------------------------------------------------------

#[component]
fn PartyPanel(tube: TubeUiContext) -> impl IntoView {
    let join_code = RwSignal::new(String::new());
    let shared = RwSignal::new(false);
    let copy_invite = move |_| {
        let Some(code) = tube
            .party
            .with_untracked(|p| p.as_ref().map(|r| r.code.clone()))
        else {
            return;
        };
        let origin = web_sys::window()
            .and_then(|w| w.location().origin().ok())
            .unwrap_or_default();
        let url = format!("{origin}{TUBE_BASE_PATH}/party/{code}");
        spawn_local(async move {
            if copy_to_clipboard(&url).await {
                tube.toast("ok", "Invite link copied.");
            } else {
                tube.toast("info", format!("Share this code: {code}"));
            }
        });
    };
    let in_party = move || tube.party.with(Option::is_some);

    view! {
        <aside class="mh-tube-party-panel" aria-label="Watch party">
            <div class="mh-dialog-head">
                <div class="mh-dialog-head-copy">
                    <h2 class="mh-dialog-title">
                        {move || {
                            tube.party
                                .with(|p| p.as_ref().map(|r| format!("Watch party · {}", r.code)))
                                .unwrap_or_else(|| "Watch party".to_string())
                        }}
                    </h2>
                </div>
                <button
                    type="button"
                    class="af-v2-icon-btn"
                    aria-label="Close the watch party panel"
                    on:click=move |_| tube.party_open.set(false)
                >
                    <Icon name=IconName::X />
                </button>
            </div>
            <Show
                when=in_party
                fallback=move || {
                    view! {
                        <div class="mh-dialog-body">
                            <p class="af-v2-hint">
                                "Watch in sync with friends on McHub. Everyone hears and sees the same moment."
                            </p>
                            <button
                                type="button"
                                class="mh-pref-row mh-tube-party-switch"
                                role="switch"
                                aria-checked=move || shared.get().to_string()
                                on:click=move |_| shared.update(|v| *v = !*v)
                            >
                                <span class="mh-pref-copy">
                                    <span class="mh-pref-title">"Let everyone control playback"</span>
                                </span>
                                <span class="mh-switch" class:mh-switch--on=move || shared.get() aria-hidden="true">
                                    <span class="mh-switch-thumb"></span>
                                </span>
                            </button>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn-primary"
                                disabled=move || tube.party_busy.get() || tube.watch.with(Option::is_none)
                                on:click=move |_| tube.party_create(shared.get_untracked())
                            >
                                <Icon name=IconName::Users />
                                "Start a watch party"
                            </button>
                            <form
                                class="af-v2-field"
                                on:submit=move |ev| {
                                    ev.prevent_default();
                                    tube.party_join(&join_code.get_untracked());
                                }
                            >
                                <label class="af-v2-label" for="tube-party-join-code">
                                    "Join with a code"
                                </label>
                                <div class="af-v2-toolbar">
                                    <input
                                        id="tube-party-join-code"
                                        class="af-v2-input"
                                        maxlength="6"
                                        autocomplete="off"
                                        autocapitalize="characters"
                                        spellcheck="false"
                                        placeholder="AB12CD"
                                        prop:value=move || join_code.get()
                                        on:input=move |ev| {
                                            join_code.set(event_target_value(&ev).to_ascii_uppercase())
                                        }
                                    />
                                    <button
                                        type="submit"
                                        class="af-v2-btn"
                                        disabled=move || join_code.with(|c| c.trim().len() != 6) || tube.party_busy.get()
                                    >
                                        "Join"
                                    </button>
                                </div>
                            </form>
                        </div>
                    }
                }
            >
                <div class="mh-dialog-body">
                    <p class="af-v2-hint">
                        {move || {
                            if tube.is_party_host() {
                                "You're hosting. Your play, pause and seeks are shared."
                            } else if tube.party_can_control() {
                                "Shared controls are on: anyone can play, pause or seek."
                            } else {
                                "The host controls playback; you stay in sync automatically."
                            }
                        }}
                    </p>
                    <Show when=move || tube.is_party_host()>
                        <button
                            type="button"
                            class="mh-pref-row mh-tube-party-switch"
                            role="switch"
                            aria-checked=move || {
                                tube.party.with(|p| p.as_ref().is_some_and(|r| r.shared_controls)).to_string()
                            }
                            on:click=move |_| {
                                let next = !tube
                                    .party
                                    .with_untracked(|p| p.as_ref().is_some_and(|r| r.shared_controls));
                                tube.party_set_shared(next);
                            }
                        >
                            <span class="mh-pref-copy">
                                <span class="mh-pref-title">"Let everyone control playback"</span>
                            </span>
                            <span
                                class="mh-switch"
                                class:mh-switch--on=move || {
                                    tube.party.with(|p| p.as_ref().is_some_and(|r| r.shared_controls))
                                }
                                aria-hidden="true"
                            >
                                <span class="mh-switch-thumb"></span>
                            </span>
                        </button>
                    </Show>
                    <div class="af-v2-toolbar">
                        <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=copy_invite>
                            <Icon name=IconName::Copy />
                            "Copy invite link"
                        </button>
                    </div>
                    <ul class="mh-tube-list" aria-label="Participants">
                        {move || {
                            tube.party
                                .with(|p| p.as_ref().map(|r| r.participants.clone()).unwrap_or_default())
                                .into_iter()
                                .map(|person| {
                                    let name = if person.display_name.trim().is_empty() {
                                        person.username.clone()
                                    } else {
                                        person.display_name.clone()
                                    };
                                    view! {
                                        <li class="mh-tube-card-meta">
                                            <Icon name=IconName::User />
                                            <span>{name}</span>
                                            {person
                                                .is_host
                                                .then(|| view! { <span class="af-v2-chip af-v2-chip--xs">"Host"</span> })}
                                        </li>
                                    }
                                })
                                .collect_view()
                        }}
                    </ul>
                </div>
                <div class="mh-dialog-foot">
                    <button
                        type="button"
                        class="af-v2-btn"
                        data-tone="bad"
                        on:click=move |_| tube.party_leave()
                    >
                        <Icon name=IconName::LogOut />
                        "Leave party"
                    </button>
                </div>
            </Show>
        </aside>
    }
}

// ---------------------------------------------------------------------------
// Dialog shell + SponsorBlock submission
// ---------------------------------------------------------------------------

/// Accessible modal shell (`.mh-backdrop` > `.mh-modal`) shared by the Tube pages. Children
/// render the `.mh-dialog-body` / `.mh-dialog-foot`.
#[component]
pub(crate) fn TubeDialog(
    #[prop(into)] title: String,
    #[prop(into)] title_id: String,
    on_close: Callback<()>,
    children: Children,
) -> impl IntoView {
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let pressed = StoredValue::new(false);
    let return_focus = StoredValue::new_local(
        web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.active_element())
            .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok()),
    );
    on_cleanup(move || {
        if let Some(Some(el)) = return_focus.try_get_value() {
            if el.is_connected() && el.get_bounding_client_rect().width() > 0.0 {
                let _ = el.focus();
            }
        }
    });
    Effect::new(move |done: Option<bool>| {
        if done == Some(true) {
            return true;
        }
        let Some(el) = dialog_ref.get() else {
            return false;
        };
        let mut focusables = Vec::new();
        collect_focusables(el.as_ref(), &mut focusables);
        if let Some(first) = focusables
            .into_iter()
            .find(|f| !f.class_list().contains("mh-dialog-close"))
        {
            let _ = first.focus();
        }
        true
    });
    let labelled = title_id.clone();
    view! {
        <div
            class="mh-backdrop"
            on:pointerdown=move |ev| pressed.set_value(ev.target() == ev.current_target())
            on:click=move |ev| {
                let was = pressed.get_value();
                pressed.set_value(false);
                if was && ev.target() == ev.current_target() {
                    on_close.run(());
                }
            }
        >
            <div
                node_ref=dialog_ref
                class="mh-modal"
                role="dialog"
                aria-modal="true"
                aria-labelledby=labelled
                on:keydown=move |ev: web_sys::KeyboardEvent| {
                    if ev.key() == "Escape" {
                        ev.prevent_default();
                        ev.stop_propagation();
                        on_close.run(());
                        return;
                    }
                    if let Some(el) = dialog_ref.get_untracked() {
                        trap_tab_in_element(&ev, el.as_ref());
                    }
                }
            >
                <div class="mh-dialog-head">
                    <div class="mh-dialog-head-copy">
                        <h2 id=title_id class="mh-dialog-title">{title}</h2>
                    </div>
                    <button
                        type="button"
                        class="af-v2-icon-btn mh-dialog-close"
                        aria-label="Close"
                        on:click=move |_| on_close.run(())
                    >
                        <Icon name=IconName::X />
                    </button>
                </div>
                {children()}
            </div>
        </div>
    }
}

#[component]
fn SponsorSubmitDialog(tube: TubeUiContext) -> impl IntoView {
    let now = tube.precise_time();
    let start = RwSignal::new(format!("{:.1}", (now - 5.0).max(0.0)));
    let end = RwSignal::new(format!("{now:.1}"));
    let category = RwSignal::new("sponsor".to_string());
    let action = RwSignal::new("skip".to_string());
    let error = RwSignal::new(None::<String>);
    let close = Callback::new(move |_| tube.sb_submit_open.set(false));

    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        let Some((video_id, bundle_duration)) = tube.watch.with_untracked(|w| {
            w.as_ref()
                .map(|w| (w.video.video_id.clone(), w.video.duration_secs))
        }) else {
            return;
        };
        let parse = |s: &str| s.trim().replace(',', ".").parse::<f64>().ok();
        let (Some(s), Some(mut e)) = (parse(&start.get_untracked()), parse(&end.get_untracked()))
        else {
            error.set(Some("Start and end must be numbers of seconds.".into()));
            return;
        };
        let action_type = action.get_untracked();
        let category_value = category.get_untracked();
        if action_type == "poi" {
            e = s;
        }
        let duration = tube.duration.get_untracked();
        let duration = if duration > 0.0 {
            duration
        } else {
            bundle_duration.map(|d| d as f64).unwrap_or(0.0)
        };
        let valid = s >= 0.0
            && (action_type == "full" || action_type == "poi" || e > s)
            && (duration <= 0.0 || e <= duration + 0.5);
        if !valid {
            error.set(Some("End must be after start and within the video.".into()));
            return;
        }
        error.set(None);
        tube.sb_submit(SponsorSubmitRequest {
            video_id,
            start_secs: s,
            end_secs: e,
            category: category_value,
            action_type,
            video_duration: duration,
        });
    };

    view! {
        <TubeDialog title="Submit a SponsorBlock segment" title_id="tube-sb-submit-title" on_close=close>
            <form class="mh-dialog-body" on:submit=submit>
                <p class="af-v2-hint">
                    "Segments you submit are shared with every SponsorBlock user. Mark only what you're sure about."
                </p>
                <div class="af-v2-field">
                    <label class="af-v2-label" for="tube-sb-start">"Start (seconds)"</label>
                    <div class="af-v2-toolbar">
                        <input
                            id="tube-sb-start"
                            class="af-v2-input"
                            inputmode="decimal"
                            prop:value=move || start.get()
                            on:input=move |ev| start.set(event_target_value(&ev))
                        />
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            on:click=move |_| start.set(format!("{:.1}", tube.precise_time()))
                        >
                            "Now"
                        </button>
                    </div>
                </div>
                <div class="af-v2-field">
                    <label class="af-v2-label" for="tube-sb-end">"End (seconds)"</label>
                    <div class="af-v2-toolbar">
                        <input
                            id="tube-sb-end"
                            class="af-v2-input"
                            inputmode="decimal"
                            disabled=move || action.get() == "poi"
                            prop:value=move || end.get()
                            on:input=move |ev| end.set(event_target_value(&ev))
                        />
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            on:click=move |_| end.set(format!("{:.1}", tube.precise_time()))
                        >
                            "Now"
                        </button>
                    </div>
                    <span class="af-v2-hint">
                        {move || format!("{} → {}", start.get(), end.get())}
                    </span>
                </div>
                <div class="af-v2-field">
                    <label class="af-v2-label" for="tube-sb-category">"Category"</label>
                    <select
                        id="tube-sb-category"
                        class="af-v2-select"
                        prop:value=move || category.get()
                        on:change=move |ev| {
                            let value = event_target_value(&ev);
                            if value == "poi_highlight" {
                                action.set("poi".into());
                            } else if action.get_untracked() == "poi" {
                                action.set("skip".into());
                            }
                            category.set(value);
                        }
                    >
                        {SPONSORBLOCK_CATEGORIES
                            .iter()
                            .map(|c| view! { <option value=*c>{category_label(c)}</option> })
                            .collect_view()}
                    </select>
                </div>
                <div class="af-v2-field">
                    <label class="af-v2-label" for="tube-sb-action">"Action"</label>
                    <select
                        id="tube-sb-action"
                        class="af-v2-select"
                        prop:value=move || action.get()
                        on:change=move |ev| action.set(event_target_value(&ev))
                    >
                        <option value="skip">"Skip"</option>
                        <option value="mute">"Mute"</option>
                        <option value="poi">"Highlight (point)"</option>
                        <option value="full">"Whole video label"</option>
                    </select>
                </div>
                {move || error.get().map(|msg| view! { <Callout tone="bad" title=msg /> })}
                <div class="mh-dialog-foot">
                    <button type="button" class="af-v2-btn" on:click=move |_| close.run(())>
                        "Cancel"
                    </button>
                    <button type="submit" class="af-v2-btn af-v2-btn-primary">
                        <Icon name=IconName::Send />
                        "Submit segment"
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> TubeStoryboardSpec {
        TubeStoryboardSpec {
            frame_width: 160,
            frame_height: 90,
            cols: 5,
            rows: 5,
            interval_secs: 2.0,
            sheet_urls: vec!["/sb/0.jpg".into(), "/sb/1.jpg".into()],
        }
    }

    #[test]
    fn storyboard_frames_map_to_sheet_offsets() {
        let s = spec();
        assert_eq!(storyboard_frame(&s, 0.0), Some(("/sb/0.jpg".into(), 0, 0)));
        // Frame 7 -> col 2, row 1.
        assert_eq!(
            storyboard_frame(&s, 14.5),
            Some(("/sb/0.jpg".into(), -320, -90))
        );
        // Frame 25 -> second sheet, first cell.
        assert_eq!(storyboard_frame(&s, 50.0), Some(("/sb/1.jpg".into(), 0, 0)));
        // Past the last sheet: clamp to its last cell.
        assert_eq!(
            storyboard_frame(&s, 1e6),
            Some(("/sb/1.jpg".into(), -640, -360))
        );
        let mut empty = spec();
        empty.sheet_urls.clear();
        assert_eq!(storyboard_frame(&empty, 1.0), None);
        let mut zero = spec();
        zero.interval_secs = 0.0;
        assert_eq!(storyboard_frame(&zero, 1.0), None);
        assert_eq!(storyboard_frame(&s, f64::NAN), None);
    }

    #[test]
    fn shortcuts_follow_youtube_bindings() {
        assert_eq!(shortcut_for("k"), Some(TubeShortcut::TogglePlay));
        assert_eq!(shortcut_for(" "), Some(TubeShortcut::TogglePlay));
        assert_eq!(shortcut_for("j"), Some(TubeShortcut::SeekBy(-10.0)));
        assert_eq!(shortcut_for("L"), Some(TubeShortcut::SeekBy(10.0)));
        assert_eq!(shortcut_for("ArrowLeft"), Some(TubeShortcut::SeekBy(-5.0)));
        assert_eq!(shortcut_for("f"), Some(TubeShortcut::Fullscreen));
        assert_eq!(shortcut_for("m"), Some(TubeShortcut::Mute));
        assert_eq!(shortcut_for("c"), Some(TubeShortcut::Captions));
        assert_eq!(shortcut_for("<"), Some(TubeShortcut::Slower));
        assert_eq!(shortcut_for(">"), Some(TubeShortcut::Faster));
        assert_eq!(shortcut_for("0"), Some(TubeShortcut::Percent(0)));
        assert_eq!(shortcut_for("7"), Some(TubeShortcut::Percent(7)));
        assert_eq!(shortcut_for("i"), Some(TubeShortcut::Mini));
        assert_eq!(shortcut_for("t"), Some(TubeShortcut::Wide));
        assert_eq!(shortcut_for("x"), None);
        assert_eq!(shortcut_for("Enter"), None);
        assert_eq!(shortcut_for("10"), None);
    }

    #[test]
    fn css_urls_are_quoted() {
        assert_eq!(css_url("/a.jpg?sig=1"), "url(\"/a.jpg?sig=1\")");
        assert_eq!(css_url("/a\"b"), "url(\"/a\\\"b\")");
    }

    #[test]
    fn settings_menu_anchor_matching_and_escape_navigation() {
        let root = PlayerMenu::Settings(TubeSettingsView::Root);
        let speed = PlayerMenu::Settings(TubeSettingsView::Speed);
        let quality = PlayerMenu::Settings(TubeSettingsView::Quality);
        let audio = PlayerMenu::Settings(TubeSettingsView::Audio);

        for view in [root, speed, quality, audio] {
            assert!(view.matches_anchor(root));
            assert!(!view.matches_anchor(PlayerMenu::Captions));
        }
        assert!(PlayerMenu::Captions.matches_anchor(PlayerMenu::Captions));
        assert!(!PlayerMenu::Captions.matches_anchor(root));

        assert_eq!(speed.escape_next(), Some(root));
        assert_eq!(quality.escape_next(), Some(root));
        assert_eq!(audio.escape_next(), Some(root));
        assert_eq!(root.escape_next(), None);
        assert_eq!(PlayerMenu::Captions.escape_next(), None);

        assert_eq!(TubeSettingsView::Root.aria_label(), "Settings");
        assert_eq!(TubeSettingsView::Speed.aria_label(), "Playback speed");
        assert_eq!(TubeSettingsView::Quality.aria_label(), "Quality");
        assert_eq!(TubeSettingsView::Audio.aria_label(), "Audio track");

        assert_eq!(TubeSettingsView::Root.root_row_selector(), None);
        assert_eq!(
            TubeSettingsView::Speed.root_row_selector(),
            Some("[data-tube-submenu='speed']")
        );
        assert_eq!(
            TubeSettingsView::Quality.root_row_selector(),
            Some("[data-tube-submenu='quality']")
        );
        assert_eq!(
            TubeSettingsView::Audio.root_row_selector(),
            Some("[data-tube-submenu='audio']")
        );
    }

    #[test]
    fn settings_value_labels_format_speed_quality_and_audio() {
        assert_eq!(speed_value_label(1.0), "Normal");
        assert_eq!(speed_value_label(0.5), "0.5×");
        assert_eq!(speed_value_label(1.25), "1.25×");
        assert_eq!(speed_value_label(1.5), "1.5×");
        assert_eq!(speed_value_label(2.0), "2×");

        assert_eq!(quality_value_label(true, Some("1080p")), "Auto (1080p)");
        assert_eq!(quality_value_label(true, Some("1080p60")), "Auto (1080p60)");
        assert_eq!(quality_value_label(true, None), "Auto");
        assert_eq!(quality_value_label(true, Some("  ")), "Auto");
        assert_eq!(quality_value_label(false, Some("720p")), "720p");
        assert_eq!(quality_value_label(false, None), "Auto");

        let vp9_4k = ShakaVariantInfo {
            height: 2160,
            frame_rate: 60.0,
            video_codec: "vp9".to_string(),
            ..Default::default()
        };
        assert_eq!(quality_option_label(&vp9_4k), "2160p60 · VP9");
        let unknown_720 = ShakaVariantInfo {
            height: 720,
            frame_rate: 30.0,
            video_codec: String::new(),
            ..Default::default()
        };
        assert_eq!(quality_option_label(&unknown_720), "720p");

        let tracks = vec![
            TubeAudioTrackOption {
                id: "en.original".to_string(),
                lang: "en".to_string(),
                label: "English".to_string(),
                is_original: true,
                is_drc: false,
            },
            TubeAudioTrackOption {
                id: "es.dub".to_string(),
                lang: "es".to_string(),
                label: "Spanish".to_string(),
                is_original: false,
                is_drc: false,
            },
        ];
        assert_eq!(
            audio_track_value_label(&tracks, Some("es.dub"), None, None),
            "Spanish"
        );
        assert_eq!(
            audio_track_value_label(&tracks, None, None, None),
            "English (original)"
        );
        assert_eq!(
            audio_track_value_label(&tracks, None, Some("es"), None),
            "Spanish"
        );
        assert_eq!(audio_track_value_label(&[], None, None, Some("fr")), "fr");
        assert_eq!(audio_track_value_label(&[], None, None, None), "English");

        assert_eq!(settings_button_label(false), "Settings");
        assert_eq!(settings_button_label(true), "Settings (watch party active)");
    }
}
