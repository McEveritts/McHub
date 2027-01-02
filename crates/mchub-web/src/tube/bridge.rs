//! Typed bindings for `/js/youtube-bridge.js`: Shaka Player 5.3.8, Picture-in-Picture, fullscreen,
//! Media Session and unload beacons for the native YouTube dock.
//!
//! The raw `wasm-bindgen` imports only exist on `wasm32`. On the host every wrapper compiles to a
//! no-op stub (`false`, empty lists, or `Err`) so `cargo test -p mchub-web --lib` stays green and
//! the pure JSON DTO helpers below stay unit-testable.
//!
//! Shaka is never given a video container (`setVideoContainer`), so captions always render as
//! native `<video>` `TextTrack` cues (styled through `video::cue`, working in iOS fullscreen).

use mchub_models::TubeCodecPref;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use web_sys::{HtmlElement, HtmlVideoElement};

use crate::tube::prefetch::LinkHints;

/// Must match `API_VERSION` exported by `js/youtube-bridge.js`.
pub const TUBE_BRIDGE_API_VERSION: u32 = 4;

/// Shaka `shaka.util.Error.Severity.CRITICAL`.
pub const SHAKA_SEVERITY_CRITICAL: u8 = 2;
/// Shaka `shaka.util.Error.Code.LOAD_INTERRUPTED`.
const SHAKA_LOAD_INTERRUPTED: u32 = 7000;

// ---------------------------------------------------------------------------
// Pure DTOs returned by the bridge (host-testable)
// ---------------------------------------------------------------------------

/// One Shaka variant (video+audio pairing) from `listShakaVariantsJson`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ShakaVariantInfo {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub frame_rate: f64,
    pub video_codec: String,
    pub audio_codec: String,
    /// Bits per second.
    pub bandwidth: f64,
    pub language: String,
    pub label: String,
    pub video_label: String,
    pub original_video_id: String,
    pub is_premium: bool,
    pub audio_roles: Vec<String>,
    pub active: bool,
}

fn original_video_id_is_premium(raw: &str) -> bool {
    raw.split(',').any(|part| {
        let seg = part.trim().split('/').next().unwrap_or_default();
        let itag = seg.split('-').next().unwrap_or_default();
        matches!(itag, "356" | "616" | "721")
    })
}

impl ShakaVariantInfo {
    pub fn is_audio_only(&self) -> bool {
        self.height == 0
    }

    /// True when this variant is an enhanced-bitrate YouTube Premium rendition
    /// (`1080p Premium` / `1080p60 Premium`).
    pub fn is_premium_quality(&self) -> bool {
        !self.is_audio_only()
            && (self.is_premium
                || self
                    .video_label
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|w| w.eq_ignore_ascii_case("premium"))
                || original_video_id_is_premium(&self.original_video_id))
    }

    /// Bucket key separating resolution, high frame rate, and Premium enhanced bitrate.
    pub fn quality_key(&self) -> (u32, Option<u32>, bool) {
        (
            self.height,
            self.high_frame_rate(),
            self.is_premium_quality(),
        )
    }

    /// True when two variants share the same audio rendition (language, label and roles).
    pub fn same_audio_track(&self, other: &Self) -> bool {
        self.language.eq_ignore_ascii_case(&other.language)
            && self.label.eq_ignore_ascii_case(&other.label)
            && self.audio_roles == other.audio_roles
    }

    /// Rounded frame rate, only when above 30 fps (`1080p60`).
    pub fn high_frame_rate(&self) -> Option<u32> {
        let fps = self.frame_rate.round();
        (fps.is_finite() && fps > 30.0).then_some(fps as u32)
    }

    /// Human label such as `1080p60 Premium`, `1080p Premium`, `1080p60`, `720p`, or `Audio`.
    pub fn quality_label(&self) -> String {
        if self.is_audio_only() {
            return "Audio".to_string();
        }
        let base = match self.high_frame_rate() {
            Some(fps) => format!("{}p{fps}", self.height),
            None => format!("{}p", self.height),
        };
        if self.is_premium_quality() {
            format!("{base} Premium")
        } else {
            base
        }
    }

    /// `H.264`, `VP9`, `AV1`, `HEVC`, or empty when unknown.
    pub fn codec_family(&self) -> &'static str {
        codec_family(&self.video_codec)
    }
}

/// Maps a codec string (`avc1.640028`, `vp09.00.40.08`, `vp9`, `av01.0.08M.08`) to a family name.
pub fn codec_family(codec: &str) -> &'static str {
    let c = codec.trim().to_ascii_lowercase();
    if c.starts_with("avc1") || c.starts_with("avc3") {
        "H.264"
    } else if c.starts_with("vp09") || c.starts_with("vp9") {
        "VP9"
    } else if c.starts_with("av01") {
        "AV1"
    } else if c.starts_with("hvc1") || c.starts_with("hev1") {
        "HEVC"
    } else {
        ""
    }
}

/// One Shaka text track from `listShakaTextTracksJson`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShakaTextTrackInfo {
    pub id: u32,
    pub language: String,
    pub label: String,
    pub kind: String,
    pub active: bool,
    pub forced: bool,
}

impl ShakaTextTrackInfo {
    pub fn display_label(&self) -> String {
        if !self.label.trim().is_empty() {
            self.label.trim().to_string()
        } else if !self.language.trim().is_empty() {
            self.language.trim().to_string()
        } else {
            format!("Track {}", self.id)
        }
    }
}

/// A Shaka error, from its `error` event or a failed load.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ShakaErrorInfo {
    pub code: u32,
    /// `shaka.util.Error.Category`: 1 network, 3 media, 4 manifest.
    pub category: u16,
    /// `1` = recoverable, `2` = critical.
    pub severity: u8,
    /// HTTP status of a failed request, or the `MediaError` code of a failed element.
    pub status: u16,
    /// The body of the failed request is one of McHub's own error messages.
    pub answered: bool,
    pub detail: String,
    /// Only a caption file is missing. Picture and sound go on.
    pub captions: bool,
}

impl Default for ShakaErrorInfo {
    fn default() -> Self {
        Self {
            code: 0,
            category: 0,
            severity: SHAKA_SEVERITY_CRITICAL,
            status: 0,
            answered: false,
            detail: String::new(),
            captions: false,
        }
    }
}

impl ShakaErrorInfo {
    /// Anything unreadable counts as critical, so a failure is never overlooked.
    pub fn parse(raw: &str) -> Self {
        serde_json::from_str(raw).unwrap_or_default()
    }

    /// Playback can't go on without a repair.
    pub fn is_critical(&self) -> bool {
        self.severity >= SHAKA_SEVERITY_CRITICAL && !self.captions
    }

    /// A newer load or an unload took over; nothing is wrong.
    pub fn is_superseded(&self) -> bool {
        self.code == SHAKA_LOAD_INTERRUPTED
    }
}

/// What to load and how (`loadShaka` / `preloadShaka`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShakaLoad {
    pub url: String,
    /// Saves Shaka a `HEAD` request to find out.
    pub mime: &'static str,
    /// Media time to start at; `0` = beginning, or the edge of a broadcast.
    pub start: f64,
    /// `0` = uncapped.
    pub max_height: u16,
    pub codec: &'static str,
    /// Empty: English when available, else the manifest's `main` track.
    pub audio_lang: String,
    pub audio_label: String,
    pub live: bool,
}

impl ShakaLoad {
    /// Equal for loads that need the same data. Where playback starts is left out: a video that
    /// was loaded ahead can start anywhere.
    fn key(&self) -> String {
        let Self {
            url,
            mime,
            start: _,
            max_height,
            codec,
            audio_lang,
            audio_label,
            live,
        } = self;
        format!("{url} {mime} {max_height} {codec} {audio_lang:?} {audio_label:?} {live}")
    }

    /// What the bridge reads.
    pub fn to_json(&self) -> String {
        let mut options = serde_json::to_value(self).unwrap_or_default();
        options["key"] = self.key().into();
        options.to_string()
    }
}

/// The seekable window of the loaded stream.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
pub struct ShakaWindow {
    /// Still growing.
    pub live: bool,
    pub start: f64,
    pub end: f64,
    /// The browser plays the address itself (`src=`), without MediaSource.
    pub native: bool,
}

/// Why `onExpired` fired: the stream URL answered HTTP 410, or the server asked for a fresh
/// extraction via `X-Tube-Reextract: 1`. Either way the UI re-fetches `/watch` and calls
/// [`ShakaPlayer::load`] again at the current position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShakaExpiryReason {
    Gone,
    Reextract,
}

impl ShakaExpiryReason {
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("reextract") {
            Self::Reextract
        } else {
            Self::Gone
        }
    }
}

/// Token `loadShaka` understands for a codec preference (`""` = let Shaka choose).
pub fn codec_pref_token(pref: TubeCodecPref) -> &'static str {
    match pref {
        TubeCodecPref::H264 => "h264",
        TubeCodecPref::Vp9 => "vp9",
        TubeCodecPref::Av1 => "av1",
        TubeCodecPref::Auto | TubeCodecPref::Unknown => "",
    }
}

fn parse_json_list<T: DeserializeOwned>(raw: &str) -> Vec<T> {
    match serde_json::from_str::<Vec<serde_json::Value>>(raw) {
        Ok(values) => values
            .into_iter()
            .filter_map(|v| serde_json::from_value(v).ok())
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub fn parse_variants_json(raw: &str) -> Vec<ShakaVariantInfo> {
    parse_json_list(raw)
}

/// Parses the single-variant JSON passed to `onVariantChanged` (empty string = none active).
pub fn parse_variant_json(raw: &str) -> Option<ShakaVariantInfo> {
    if raw.trim().is_empty() {
        return None;
    }
    serde_json::from_str(raw).ok()
}

pub fn parse_text_tracks_json(raw: &str) -> Vec<ShakaTextTrackInfo> {
    parse_json_list(raw)
}

/// Collapses Shaka's variant list (one entry per audio x video pairing) into a quality menu:
/// one entry per `height` + high-frame-rate + Premium bucket, scoped to the active audio track so
/// changing resolution never switches the audio language, preferring the active variant and
/// otherwise the highest bandwidth. Audio-only variants are excluded. Sorted best-first, with
/// Premium enhanced-bitrate rungs ahead of standard rungs at the same resolution and frame rate.
pub fn quality_ladder(variants: &[ShakaVariantInfo]) -> Vec<ShakaVariantInfo> {
    let video_variants: Vec<&ShakaVariantInfo> =
        variants.iter().filter(|v| !v.is_audio_only()).collect();
    let active_audio = video_variants
        .iter()
        .copied()
        .find(|v| v.active)
        .or_else(|| variants.iter().find(|v| v.active));
    let scoped: Vec<&ShakaVariantInfo> = match active_audio {
        Some(active) => {
            let matching: Vec<&ShakaVariantInfo> = video_variants
                .iter()
                .copied()
                .filter(|v| v.same_audio_track(active))
                .collect();
            if matching.is_empty() {
                video_variants
            } else {
                matching
            }
        }
        None => video_variants,
    };
    let mut ladder: Vec<ShakaVariantInfo> = Vec::new();
    for v in scoped {
        let key = v.quality_key();
        match ladder.iter_mut().find(|e| e.quality_key() == key) {
            Some(existing) => {
                let better = (v.active && !existing.active)
                    || (v.active == existing.active && v.bandwidth > existing.bandwidth);
                if better {
                    *existing = v.clone();
                }
            }
            None => ladder.push(v.clone()),
        }
    }
    ladder.sort_by(|a, b| {
        b.height
            .cmp(&a.height)
            .then_with(|| {
                b.high_frame_rate()
                    .unwrap_or(0)
                    .cmp(&a.high_frame_rate().unwrap_or(0))
            })
            .then_with(|| b.is_premium_quality().cmp(&a.is_premium_quality()))
    });
    ladder
}

/// Finds the ladder entry matching a previously chosen `(height, high_frame_rate, is_premium)`.
/// Falls back to the same `(height, high_frame_rate)` if a re-extraction no longer carries the
/// Premium rendition (e.g. after falling back to a non-Premium client).
pub fn find_quality_variant(
    variants: &[ShakaVariantInfo],
    wanted: (u32, Option<u32>, bool),
) -> Option<ShakaVariantInfo> {
    let ladder = quality_ladder(variants);
    ladder
        .iter()
        .find(|v| v.quality_key() == wanted)
        .or_else(|| {
            ladder
                .iter()
                .find(|v| (v.height, v.high_frame_rate()) == (wanted.0, wanted.1))
        })
        .cloned()
}

// ---------------------------------------------------------------------------
// Callback bundles
// ---------------------------------------------------------------------------

/// Callbacks registered once per dock lifecycle by [`ShakaPlayer::attach`].
pub struct ShakaCallbacks {
    pub on_error: Box<dyn FnMut(ShakaErrorInfo)>,
    pub on_buffering: Box<dyn FnMut(bool)>,
    /// `None` when Shaka reports no active variant (e.g. after unload).
    pub on_variant_changed: Box<dyn FnMut(Option<ShakaVariantInfo>)>,
    /// Fires at most once per [`ShakaPlayer::load`].
    pub on_expired: Box<dyn FnMut(ShakaExpiryReason)>,
}

/// Media Session action handlers. `None` hides the matching OS button.
pub struct TubeMediaSessionHandlers {
    pub on_play: Box<dyn FnMut()>,
    pub on_pause: Box<dyn FnMut()>,
    /// Receives the requested offset in seconds (defaults to 10).
    pub on_seek_backward: Option<Box<dyn FnMut(f64)>>,
    pub on_seek_forward: Option<Box<dyn FnMut(f64)>>,
    pub on_prev: Option<Box<dyn FnMut()>>,
    pub on_next: Option<Box<dyn FnMut()>>,
    /// Receives the absolute target time in seconds.
    pub on_seek_to: Option<Box<dyn FnMut(f64)>>,
}

// ---------------------------------------------------------------------------
// Raw imports (wasm32 only)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
mod ffi {
    use js_sys::{Function, Promise};
    use wasm_bindgen::prelude::*;
    use web_sys::HtmlVideoElement;

    #[wasm_bindgen(module = "/js/youtube-bridge.js")]
    extern "C" {
        #[wasm_bindgen(js_name = apiVersion)]
        pub fn api_version() -> u32;

        #[wasm_bindgen(js_name = isShakaSupported)]
        pub fn is_shaka_supported() -> Promise;

        #[wasm_bindgen(js_name = attachShaka)]
        pub fn attach_shaka(
            video: &HtmlVideoElement,
            on_error: &Function,
            on_buffering: &Function,
            on_variant_changed: &Function,
            on_expired: &Function,
        ) -> Promise;

        #[wasm_bindgen(js_name = loadShaka)]
        pub fn load_shaka(player: &JsValue, options_json: &str) -> Promise;

        #[wasm_bindgen(js_name = preloadShaka)]
        pub fn preload_shaka(player: &JsValue, options_json: &str);

        #[wasm_bindgen(js_name = dropShakaPreload)]
        pub fn drop_shaka_preload(player: &JsValue);

        #[wasm_bindgen(js_name = resumeShaka)]
        pub fn resume_shaka(player: &JsValue) -> bool;

        #[wasm_bindgen(js_name = setShakaBuffer)]
        pub fn set_shaka_buffer(player: &JsValue, goal_secs: f64, behind_secs: f64);

        #[wasm_bindgen(js_name = shakaWindowJson)]
        pub fn shaka_window_json(player: &JsValue) -> String;

        #[wasm_bindgen(js_name = rememberBandwidth)]
        pub fn remember_bandwidth(player: &JsValue);

        #[wasm_bindgen(js_name = linkHintsJson)]
        pub fn link_hints_json() -> String;

        #[wasm_bindgen(js_name = whenIdle)]
        pub fn when_idle(callback: &JsValue);

        #[wasm_bindgen(js_name = unloadShaka)]
        pub fn unload_shaka(player: &JsValue) -> Promise;

        #[wasm_bindgen(js_name = listShakaVariantsJson)]
        pub fn list_shaka_variants_json(player: &JsValue) -> String;

        #[wasm_bindgen(js_name = selectShakaVariant)]
        pub fn select_shaka_variant(player: &JsValue, variant_id: u32) -> bool;

        #[wasm_bindgen(js_name = setShakaAbr)]
        pub fn set_shaka_abr(player: &JsValue, enabled: bool, max_height: u32);

        #[wasm_bindgen(js_name = selectShakaAudioLang)]
        pub fn select_shaka_audio_lang(player: &JsValue, lang: &str, label: &str) -> bool;

        #[wasm_bindgen(js_name = listShakaTextTracksJson)]
        pub fn list_shaka_text_tracks_json(player: &JsValue) -> String;

        #[wasm_bindgen(js_name = addShakaTextTrack)]
        pub fn add_shaka_text_track(
            player: &JsValue,
            vtt_url: &str,
            lang: &str,
            label: &str,
        ) -> Promise;

        #[wasm_bindgen(js_name = selectShakaTextTrack)]
        pub fn select_shaka_text_track(player: &JsValue, lang_or_empty: &str) -> bool;

        #[wasm_bindgen(js_name = destroyShaka)]
        pub fn destroy_shaka(player: &JsValue) -> Promise;

        #[wasm_bindgen(js_name = requestVideoPip)]
        pub fn request_video_pip(video: &HtmlVideoElement) -> Promise;

        #[wasm_bindgen(js_name = exitVideoPip)]
        pub fn exit_video_pip() -> Promise;

        #[wasm_bindgen(js_name = isInPip)]
        pub fn is_in_pip() -> bool;

        #[wasm_bindgen(js_name = enterFullscreen)]
        pub fn enter_fullscreen(container: &JsValue, video: &HtmlVideoElement) -> Promise;

        #[wasm_bindgen(js_name = exitFullscreen)]
        pub fn exit_fullscreen() -> Promise;

        #[wasm_bindgen(js_name = setTubeMediaSession)]
        #[allow(clippy::too_many_arguments)]
        pub fn set_tube_media_session(
            title: &str,
            artist: &str,
            artwork_url: &str,
            on_play: &Function,
            on_pause: &Function,
            on_seek_backward: &JsValue,
            on_seek_forward: &JsValue,
            on_prev: &JsValue,
            on_next: &JsValue,
            on_seek_to: &JsValue,
        );

        #[wasm_bindgen(js_name = updateTubePositionState)]
        pub fn update_tube_position_state(duration: f64, playback_rate: f64, position: f64);

        #[wasm_bindgen(js_name = setLivePositionState)]
        pub fn set_live_position_state();

        #[wasm_bindgen(js_name = clearTubeMediaSession)]
        pub fn clear_tube_media_session();

        #[wasm_bindgen(js_name = sendBeaconText)]
        pub fn send_beacon_text(url: &str, text_payload: &str) -> bool;
    }
}

#[cfg(target_arch = "wasm32")]
mod glue {
    use wasm_bindgen::{JsCast, JsValue};

    pub async fn await_bool(promise: js_sys::Promise) -> bool {
        wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub async fn await_unit(promise: js_sys::Promise) -> Result<(), String> {
        wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .map(|_| ())
            .map_err(js_error_text)
    }

    pub fn js_error_text(err: JsValue) -> String {
        if let Some(e) = err.dyn_ref::<js_sys::Error>() {
            return String::from(e.message());
        }
        err.as_string()
            .unwrap_or_else(|| "tube bridge error".to_string())
    }

    pub fn function_of<T: ?Sized>(
        closure: &wasm_bindgen::closure::Closure<T>,
    ) -> &js_sys::Function {
        closure.as_ref().unchecked_ref()
    }
}

#[cfg(target_arch = "wasm32")]
struct ShakaClosures {
    _on_error: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
    _on_buffering: wasm_bindgen::closure::Closure<dyn FnMut(bool)>,
    _on_variant_changed: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
    _on_expired: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
}

// ---------------------------------------------------------------------------
// Shaka player handle
// ---------------------------------------------------------------------------

/// The ONE `shaka.Player` a dock keeps for its whole lifecycle. Owns the JS callbacks; call
/// [`ShakaPlayer::destroy`] when the dock unmounts.
pub struct ShakaPlayer {
    #[cfg(target_arch = "wasm32")]
    handle: wasm_bindgen::JsValue,
    #[cfg(target_arch = "wasm32")]
    _closures: ShakaClosures,
    #[cfg(not(target_arch = "wasm32"))]
    _host: (),
}

impl ShakaPlayer {
    /// Lazy-loads Shaka (first call only), creates the player and attaches it to `video`.
    pub async fn attach(
        video: &HtmlVideoElement,
        callbacks: ShakaCallbacks,
    ) -> Result<Self, String> {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::closure::Closure;

            let ShakaCallbacks {
                mut on_error,
                mut on_buffering,
                mut on_variant_changed,
                mut on_expired,
            } = callbacks;
            let closures = ShakaClosures {
                _on_error: Closure::new(move |json: String| {
                    on_error(ShakaErrorInfo::parse(&json));
                }),
                _on_buffering: Closure::new(move |buffering: bool| on_buffering(buffering)),
                _on_variant_changed: Closure::new(move |json: String| {
                    on_variant_changed(parse_variant_json(&json));
                }),
                _on_expired: Closure::new(move |reason: String| {
                    on_expired(ShakaExpiryReason::parse(&reason));
                }),
            };
            let promise = ffi::attach_shaka(
                video,
                glue::function_of(&closures._on_error),
                glue::function_of(&closures._on_buffering),
                glue::function_of(&closures._on_variant_changed),
                glue::function_of(&closures._on_expired),
            );
            let handle = wasm_bindgen_futures::JsFuture::from(promise)
                .await
                .map_err(glue::js_error_text)?;
            Ok(Self {
                handle,
                _closures: closures,
            })
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (video, callbacks);
            Err("Shaka Player is only available in the browser".to_string())
        }
    }

    /// Loads a stream (unloading the previous one first), using what [`ShakaPlayer::preload`]
    /// already fetched for the same address and settings.
    pub async fn load(&self, options: &ShakaLoad) -> Result<(), ShakaErrorInfo> {
        #[cfg(target_arch = "wasm32")]
        {
            let promise = ffi::load_shaka(&self.handle, &options.to_json());
            match wasm_bindgen_futures::JsFuture::from(promise).await {
                Ok(answer) => match answer.as_string().as_deref() {
                    Some("") => Ok(()),
                    Some(raw) => Err(ShakaErrorInfo::parse(raw)),
                    None => Err(ShakaErrorInfo::default()),
                },
                Err(err) => Err(ShakaErrorInfo {
                    detail: glue::js_error_text(err),
                    ..ShakaErrorInfo::default()
                }),
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = options;
            Err(ShakaErrorInfo {
                detail: "Shaka Player is only available in the browser".to_string(),
                ..ShakaErrorInfo::default()
            })
        }
    }

    /// Fetches the start of the video expected next while the current one plays. One at a time;
    /// a new one or a load of something else drops it.
    pub fn preload(&self, options: &ShakaLoad) {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::preload_shaka(&self.handle, &options.to_json());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = options;
        }
    }

    pub fn drop_preload(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::drop_shaka_preload(&self.handle);
        }
    }

    /// Continues streaming after an error. `false` when nothing is loaded to continue.
    pub fn resume(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::resume_shaka(&self.handle)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            false
        }
    }

    /// Seconds to keep buffered ahead of and behind the playhead.
    pub fn set_buffer(&self, goal_secs: f64, behind_secs: f64) {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::set_shaka_buffer(&self.handle, goal_secs, behind_secs);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (goal_secs, behind_secs);
        }
    }

    /// `None` while nothing is loaded.
    pub fn window(&self) -> Option<ShakaWindow> {
        #[cfg(target_arch = "wasm32")]
        {
            serde_json::from_str(&ffi::shaka_window_json(&self.handle)).ok()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            None
        }
    }

    /// Stores the measured bandwidth on this device for the next visit.
    pub fn remember_bandwidth(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::remember_bandwidth(&self.handle);
        }
    }

    pub async fn unload(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = glue::await_unit(ffi::unload_shaka(&self.handle)).await;
        }
    }

    pub fn variants(&self) -> Vec<ShakaVariantInfo> {
        #[cfg(target_arch = "wasm32")]
        {
            parse_variants_json(&ffi::list_shaka_variants_json(&self.handle))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Vec::new()
        }
    }

    /// Disables ABR and pins `variant_id`. Returns `false` when the id is unknown.
    pub fn select_variant(&self, variant_id: u32) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::select_shaka_variant(&self.handle, variant_id)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = variant_id;
            false
        }
    }

    /// Re-enables (or disables) ABR with an optional height cap (`0` = uncapped).
    pub fn set_abr(&self, enabled: bool, max_height: u16) {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::set_shaka_abr(&self.handle, enabled, u32::from(max_height));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (enabled, max_height);
        }
    }

    pub fn select_audio_track(&self, lang: &str, label: Option<&str>) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::select_shaka_audio_lang(&self.handle, lang, label.unwrap_or(""))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (lang, label);
            false
        }
    }

    pub fn select_audio_lang(&self, lang: &str) -> bool {
        self.select_audio_track(lang, None)
    }

    pub fn text_tracks(&self) -> Vec<ShakaTextTrackInfo> {
        #[cfg(target_arch = "wasm32")]
        {
            parse_text_tracks_json(&ffi::list_shaka_text_tracks_json(&self.handle))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Vec::new()
        }
    }

    /// Side-loads a WebVTT caption (`TubeCaptionTrack::vtt_url`) after [`ShakaPlayer::load`].
    pub async fn add_text_track(&self, vtt_url: &str, lang: &str, label: &str) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            glue::await_bool(ffi::add_shaka_text_track(
                &self.handle,
                vtt_url,
                lang,
                label,
            ))
            .await
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (vtt_url, lang, label);
            false
        }
    }

    /// Shows the native caption track for `lang`; `None` hides captions.
    pub fn select_text_track(&self, lang: Option<&str>) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::select_shaka_text_track(&self.handle, lang.unwrap_or(""))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = lang;
            false
        }
    }

    /// Destroys the JS player, then drops the Rust callbacks.
    pub async fn destroy(self) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = glue::await_unit(ffi::destroy_shaka(&self.handle)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Media Session
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
struct MediaSessionClosures {
    _on_play: wasm_bindgen::closure::Closure<dyn FnMut()>,
    _on_pause: wasm_bindgen::closure::Closure<dyn FnMut()>,
    _on_seek_backward: Option<wasm_bindgen::closure::Closure<dyn FnMut(f64)>>,
    _on_seek_forward: Option<wasm_bindgen::closure::Closure<dyn FnMut(f64)>>,
    _on_prev: Option<wasm_bindgen::closure::Closure<dyn FnMut()>>,
    _on_next: Option<wasm_bindgen::closure::Closure<dyn FnMut()>>,
    _on_seek_to: Option<wasm_bindgen::closure::Closure<dyn FnMut(f64)>>,
}

/// Keeps the Media Session handlers alive. Replace by installing a new one; call
/// [`TubeMediaSession::clear`] when playback ends (guarded by the shared [`MediaSessionLease`]
/// so a stale YouTube session never clears Music's or Jellyfin's lock-screen controls).
pub struct TubeMediaSession {
    lease: crate::playback_arbiter::MediaSessionLease,
    #[cfg(target_arch = "wasm32")]
    _closures: MediaSessionClosures,
}

impl TubeMediaSession {
    pub fn install(
        title: &str,
        artist: &str,
        artwork_url: &str,
        handlers: TubeMediaSessionHandlers,
    ) -> Self {
        let lease = crate::playback_arbiter::playback_arbiter()
            .claim(crate::playback_arbiter::PlayerSource::Tube);
        Self::install_with_lease(lease, title, artist, artwork_url, handlers)
    }

    pub fn install_with_lease(
        lease: crate::playback_arbiter::MediaSessionLease,
        title: &str,
        artist: &str,
        artwork_url: &str,
        handlers: TubeMediaSessionHandlers,
    ) -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::closure::Closure;
            use wasm_bindgen::JsValue;

            let TubeMediaSessionHandlers {
                on_play,
                on_pause,
                on_seek_backward,
                on_seek_forward,
                on_prev,
                on_next,
                on_seek_to,
            } = handlers;
            let closures = MediaSessionClosures {
                _on_play: Closure::wrap(on_play),
                _on_pause: Closure::wrap(on_pause),
                _on_seek_backward: on_seek_backward.map(Closure::wrap),
                _on_seek_forward: on_seek_forward.map(Closure::wrap),
                _on_prev: on_prev.map(Closure::wrap),
                _on_next: on_next.map(Closure::wrap),
                _on_seek_to: on_seek_to.map(Closure::wrap),
            };
            fn optional<T: ?Sized>(c: &Option<Closure<T>>) -> JsValue {
                c.as_ref()
                    .map(|c| JsValue::from(glue::function_of(c).clone()))
                    .unwrap_or(JsValue::UNDEFINED)
            }
            lease.if_current(|| {
                ffi::set_tube_media_session(
                    title,
                    artist,
                    artwork_url,
                    glue::function_of(&closures._on_play),
                    glue::function_of(&closures._on_pause),
                    &optional(&closures._on_seek_backward),
                    &optional(&closures._on_seek_forward),
                    &optional(&closures._on_prev),
                    &optional(&closures._on_next),
                    &optional(&closures._on_seek_to),
                );
            });
            Self {
                lease,
                _closures: closures,
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (title, artist, artwork_url, handlers);
            Self { lease }
        }
    }

    /// Removes every handler and the metadata only if this lease still owns Media Session.
    pub fn clear(self) {
        self.lease.release_and_clear(clear_tube_media_session);
    }
}

pub fn update_tube_position_state(duration: f64, playback_rate: f64, position: f64) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::update_tube_position_state(duration, playback_rate, position);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (duration, playback_rate, position);
    }
}

/// Tells the system player that this is a broadcast without a length.
pub fn set_live_position_state() {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::set_live_position_state();
    }
}

pub fn clear_tube_media_session() {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::clear_tube_media_session();
    }
}

// ---------------------------------------------------------------------------
// Capabilities, PiP, fullscreen, beacons
// ---------------------------------------------------------------------------

/// The JS bridge's `API_VERSION` (host: [`TUBE_BRIDGE_API_VERSION`]).
pub fn api_version() -> u32 {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::api_version()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        TUBE_BRIDGE_API_VERSION
    }
}

/// `true` when the loaded bridge matches the version this WASM build expects.
pub fn bridge_version_matches() -> bool {
    api_version() == TUBE_BRIDGE_API_VERSION
}

/// Loads Shaka if needed and asks `shaka.Player.isBrowserSupported()`.
pub async fn is_shaka_supported() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        glue::await_bool(ffi::is_shaka_supported()).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

/// Whether pages can feed media to the player themselves. Older iPhones can't: they only play
/// addresses, and among manifests only HLS.
pub fn has_media_source() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        ["MediaSource", "ManagedMediaSource"].iter().any(|name| {
            js_sys::Reflect::get(&js_sys::global(), &(*name).into())
                .is_ok_and(|api| api.is_truthy())
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

/// What the browser says about the connection.
pub fn link_hints() -> LinkHints {
    #[cfg(target_arch = "wasm32")]
    {
        serde_json::from_str(&ffi::link_hints_json()).unwrap_or_default()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        LinkHints::default()
    }
}

/// Runs `task` once the browser has nothing better to do.
pub fn when_idle(task: impl FnOnce() + 'static) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::when_idle(&wasm_bindgen::closure::Closure::once_into_js(task));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = task;
    }
}

/// Must be called from a user gesture. Uses the standard API or Safari presentation mode.
pub async fn request_video_pip(video: &HtmlVideoElement) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        glue::await_bool(ffi::request_video_pip(video)).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = video;
        false
    }
}

pub async fn exit_video_pip() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        glue::await_bool(ffi::exit_video_pip()).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

pub fn is_in_pip() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::is_in_pip()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

/// Element fullscreen on `container` (falls back to the video, then to iPhone
/// `webkitEnterFullscreen`). Must be called from a user gesture.
pub async fn enter_fullscreen(container: Option<&HtmlElement>, video: &HtmlVideoElement) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let container = container
            .map(|c| wasm_bindgen::JsValue::from(c.clone()))
            .unwrap_or(wasm_bindgen::JsValue::UNDEFINED);
        glue::await_bool(ffi::enter_fullscreen(&container, video)).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (container, video);
        false
    }
}

pub async fn exit_fullscreen() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        glue::await_bool(ffi::exit_fullscreen()).await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

/// `navigator.sendBeacon` with a `text/plain` body (no CORS preflight), falling back to a
/// keepalive `fetch`. Returns `true` only when the beacon itself was queued.
pub fn send_beacon_text(url: &str, text_payload: &str) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::send_beacon_text(url, text_payload)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (url, text_payload);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variant(id: u32, height: u32, fps: f64, bw: f64, active: bool) -> ShakaVariantInfo {
        ShakaVariantInfo {
            id,
            width: height * 16 / 9,
            height,
            frame_rate: fps,
            video_codec: "avc1.640028".into(),
            audio_codec: "mp4a.40.2".into(),
            bandwidth: bw,
            language: "en".into(),
            label: "English".into(),
            video_label: String::new(),
            original_video_id: String::new(),
            is_premium: false,
            audio_roles: vec!["main".into()],
            active,
        }
    }

    #[test]
    fn parses_variant_list_and_skips_malformed_items() {
        let raw = r#"[
            {"id":1,"width":1920,"height":1080,"frameRate":60,"videoCodec":"vp09.00.40.08","audioCodec":"opus","bandwidth":4500000,"language":"en","active":true},
            {"id":null,"height":"tall"},
            {"id":2,"height":720,"futureField":"ignored"}
        ]"#;
        let list = parse_variants_json(raw);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].quality_label(), "1080p60");
        assert_eq!(list[0].codec_family(), "VP9");
        assert!(list[0].active);
        assert_eq!(list[1].quality_label(), "720p");
        assert_eq!(list[1].bandwidth, 0.0);
        assert!(parse_variants_json("not json").is_empty());
        assert!(parse_variants_json("").is_empty());
    }

    #[test]
    fn parses_single_variant_and_empty_payload() {
        assert_eq!(parse_variant_json(""), None);
        assert_eq!(parse_variant_json("   "), None);
        let v = parse_variant_json(r#"{"id":7,"height":480,"frameRate":30}"#).unwrap();
        assert_eq!(v.id, 7);
        assert_eq!(v.quality_label(), "480p");
        assert_eq!(v.high_frame_rate(), None);
    }

    #[test]
    fn parses_text_tracks_and_labels() {
        let raw = r#"[{"id":3,"language":"en","label":"English","kind":"subtitles","active":true,"forced":false},
                      {"id":4,"language":"de","label":"","kind":"subtitles"},
                      {"id":5}]"#;
        let tracks = parse_text_tracks_json(raw);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].display_label(), "English");
        assert_eq!(tracks[1].display_label(), "de");
        assert_eq!(tracks[2].display_label(), "Track 5");
    }

    #[test]
    fn quality_ladder_dedupes_by_height_and_fps() {
        let variants = vec![
            variant(1, 720, 30.0, 2_000_000.0, false),
            variant(2, 720, 30.0, 2_500_000.0, false),
            variant(3, 1080, 60.0, 6_000_000.0, false),
            variant(4, 1080, 30.0, 4_000_000.0, true),
            variant(5, 1080, 30.0, 4_500_000.0, false),
            variant(6, 0, 0.0, 128_000.0, false),
        ];
        let ladder = quality_ladder(&variants);
        let labels: Vec<String> = ladder.iter().map(|v| v.quality_label()).collect();
        assert_eq!(labels, vec!["1080p60", "1080p", "720p"]);
        // Active variant wins over a higher-bandwidth sibling; otherwise highest bandwidth.
        assert_eq!(ladder[1].id, 4);
        assert_eq!(ladder[2].id, 2);
    }

    #[test]
    fn quality_ladder_keeps_active_audio_track_when_other_lang_has_higher_bitrate() {
        let mut ar_720 = variant(10, 720, 30.0, 2_800_000.0, false);
        ar_720.language = "ar".into();
        ar_720.label = "Arabic".into();
        ar_720.audio_roles = vec!["alternate".into()];

        let en_720 = variant(11, 720, 30.0, 2_500_000.0, false);
        let en_1080_active = variant(12, 1080, 30.0, 4_000_000.0, true);

        let mut en_drc_720 = variant(13, 720, 30.0, 2_600_000.0, false);
        en_drc_720.label = "English (stable volume)".into();
        en_drc_720.audio_roles = vec!["alternate".into()];

        let ladder = quality_ladder(&[ar_720, en_720, en_1080_active, en_drc_720]);
        assert_eq!(ladder.len(), 2);
        assert_eq!(ladder[0].id, 12);
        assert_eq!(
            ladder[1].id, 11,
            "720p must keep English non-DRC, not Arabic or DRC"
        );
        assert_eq!(ladder[1].language, "en");
    }

    #[test]
    fn codec_tokens_and_families() {
        assert_eq!(codec_pref_token(TubeCodecPref::H264), "h264");
        assert_eq!(codec_pref_token(TubeCodecPref::Vp9), "vp9");
        assert_eq!(codec_pref_token(TubeCodecPref::Av1), "av1");
        assert_eq!(codec_pref_token(TubeCodecPref::Auto), "");
        assert_eq!(codec_pref_token(TubeCodecPref::Unknown), "");
        assert_eq!(codec_family("avc1.4d401f"), "H.264");
        assert_eq!(codec_family("vp9"), "VP9");
        assert_eq!(codec_family("av01.0.08M.08"), "AV1");
        assert_eq!(codec_family("hev1.1.6.L93"), "HEVC");
        assert_eq!(codec_family("mystery"), "");
    }

    #[test]
    fn error_info_and_expiry_reason_are_defensive() {
        let e = ShakaErrorInfo::parse(
            r#"{"code":1001,"category":1,"severity":1,"status":503,"detail":"net"}"#,
        );
        assert_eq!((e.code, e.category, e.status), (1001, 1, 503));
        assert!(!e.is_critical());
        assert!(!e.is_superseded());
        assert!(ShakaErrorInfo::parse(r#"{"code":7000,"severity":2}"#).is_superseded());
        let e = ShakaErrorInfo::parse("not json");
        assert_eq!(e.code, 0);
        assert!(e.is_critical());
        assert_eq!(
            ShakaExpiryReason::parse("reextract"),
            ShakaExpiryReason::Reextract
        );
        assert_eq!(ShakaExpiryReason::parse("gone"), ShakaExpiryReason::Gone);
        assert_eq!(ShakaExpiryReason::parse("???"), ShakaExpiryReason::Gone);
    }

    fn load() -> ShakaLoad {
        ShakaLoad {
            url: "/m.mpd".into(),
            mime: "application/dash+xml",
            start: 12.5,
            max_height: 1080,
            codec: "vp9",
            audio_lang: "en".into(),
            audio_label: "English".into(),
            live: true,
        }
    }

    #[test]
    fn load_options_use_the_names_the_bridge_reads() {
        let json: serde_json::Value = serde_json::from_str(&load().to_json()).unwrap();
        for key in [
            "url",
            "mime",
            "start",
            "maxHeight",
            "codec",
            "audioLang",
            "audioLabel",
            "live",
            "key",
        ] {
            assert!(json.get(key).is_some(), "{key}");
            assert!(
                include_str!("../../js/youtube-bridge.js").contains(&format!("options.{key}")),
                "{key} is not read by the bridge"
            );
        }
    }

    #[test]
    fn a_video_loaded_ahead_is_only_used_with_the_same_settings() {
        let ahead = load();
        let elsewhere = ShakaLoad {
            start: 0.0,
            ..load()
        };
        assert_eq!(elsewhere.key(), ahead.key(), "it can start anywhere");
        for changed in [
            ShakaLoad {
                url: "/other.mpd".into(),
                ..load()
            },
            ShakaLoad {
                codec: "h264",
                ..load()
            },
            ShakaLoad {
                audio_lang: "de".into(),
                ..load()
            },
            ShakaLoad {
                audio_label: "Commentary".into(),
                ..load()
            },
            ShakaLoad {
                max_height: 480,
                ..load()
            },
            ShakaLoad {
                live: false,
                ..load()
            },
        ] {
            assert_ne!(changed.key(), ahead.key(), "{changed:?}");
        }
    }

    #[test]
    fn a_missing_caption_file_does_not_break_playback() {
        let error = |raw: &str| ShakaErrorInfo::parse(raw);
        assert!(error(r#"{"code":1001,"category":1,"severity":2,"status":503}"#).is_critical());
        assert!(
            !error(r#"{"code":1001,"category":1,"severity":2,"status":503,"captions":true}"#)
                .is_critical()
        );
        let bridge = include_str!("../../js/youtube-bridge.js");
        assert!(
            bridge.contains("ignoreTextStreamFailures: true"),
            "Shaka stops the whole stream otherwise"
        );
    }

    #[test]
    fn host_stubs_are_inert() {
        assert!(bridge_version_matches());
        assert!(!send_beacon_text("/api/hub/tube/progress", "{}"));
        assert!(!is_in_pip());
        update_tube_position_state(10.0, 1.0, 5.0);
        clear_tube_media_session();
    }

    #[test]
    fn premium_variants_annotate_label_bucket_and_restore_cleanly() {
        // Parses explicit isPremium, DASH videoLabel, DASH originalVideoId, and HLS originalVideoId.
        let raw = r#"[
            {"id":1,"width":1920,"height":1080,"frameRate":30,"videoCodec":"vp9","bandwidth":4500000,"language":"en","label":"English","videoLabel":"Premium","originalVideoId":"356","isPremium":true,"audioRoles":["main"],"active":true},
            {"id":2,"width":1920,"height":1080,"frameRate":30,"videoCodec":"avc1.640028","bandwidth":2500000,"language":"en","label":"English","originalVideoId":"137","audioRoles":["main"],"active":false},
            {"id":3,"width":1920,"height":1080,"frameRate":60,"videoCodec":"av01.0.09M.08","bandwidth":1942000,"language":"en","label":"English","videoLabel":"Premium","originalVideoId":"721","audioRoles":["main"],"active":false},
            {"id":4,"width":1920,"height":1080,"frameRate":60,"videoCodec":"avc1.64002a","bandwidth":3690000,"language":"en","label":"English","originalVideoId":"299","audioRoles":["main"],"active":false},
            {"id":5,"width":1280,"height":720,"frameRate":30,"videoCodec":"avc1.4d401f","bandwidth":1200000,"language":"en","label":"English","originalVideoId":"136","audioRoles":["main"],"active":false}
        ]"#;
        let variants = parse_variants_json(raw);
        assert_eq!(variants.len(), 5);
        assert!(variants[0].is_premium_quality());
        assert_eq!(variants[0].quality_label(), "1080p Premium");
        assert!(!variants[1].is_premium_quality());
        assert_eq!(variants[1].quality_label(), "1080p");
        assert!(variants[2].is_premium_quality());
        assert_eq!(variants[2].quality_label(), "1080p60 Premium");
        assert!(!variants[3].is_premium_quality());
        assert_eq!(variants[3].quality_label(), "1080p60");

        // HLS itag 616 and hashed DASH ids are recognized even without isPremium/videoLabel.
        let hls_616 = parse_variant_json(
            r#"{"id":9,"height":1080,"frameRate":30,"videoCodec":"vp09.00.40.08","originalVideoId":"616/index.m3u8"}"#,
        )
        .unwrap();
        assert!(hls_616.is_premium_quality());
        assert_eq!(hls_616.quality_label(), "1080p Premium");
        let dashed_356 = parse_variant_json(
            r#"{"id":10,"height":1080,"frameRate":30,"videoCodec":"vp9","originalVideoId":"356-deadbeef"}"#,
        )
        .unwrap();
        assert!(dashed_356.is_premium_quality());
        let audio_only =
            parse_variant_json(r#"{"id":11,"height":0,"isPremium":true,"videoLabel":"Premium"}"#)
                .unwrap();
        assert!(!audio_only.is_premium_quality());
        assert_eq!(audio_only.quality_label(), "Audio");

        // Ladder keeps Premium separate from and ahead of standard at both 60fps and 30fps,
        // even when 1080p60 Premium AV1 (1.94 Mbps) has lower bitrate than 1080p60 H.264 (3.69 Mbps).
        let ladder = quality_ladder(&variants);
        let labels: Vec<String> = ladder.iter().map(|v| v.quality_label()).collect();
        assert_eq!(
            labels,
            vec![
                "1080p60 Premium",
                "1080p60",
                "1080p Premium",
                "1080p",
                "720p",
            ]
        );
        assert_eq!(ladder[0].id, 3);
        assert_eq!(ladder[1].id, 4);
        assert_eq!(ladder[2].id, 1);
        assert_eq!(ladder[3].id, 2);

        // Choice restoration distinguishes Premium vs standard, and falls back to standard if
        // Premium disappears on a fallback client.
        assert_eq!(
            find_quality_variant(&variants, (1080, Some(60), true)).map(|v| v.id),
            Some(3)
        );
        assert_eq!(
            find_quality_variant(&variants, (1080, Some(60), false)).map(|v| v.id),
            Some(4)
        );
        assert_eq!(
            find_quality_variant(&variants, (1080, None, true)).map(|v| v.id),
            Some(1)
        );
        assert_eq!(
            find_quality_variant(&variants, (1080, None, false)).map(|v| v.id),
            Some(2)
        );
        let standard_only: Vec<ShakaVariantInfo> = variants
            .iter()
            .filter(|v| !v.is_premium_quality())
            .cloned()
            .collect();
        assert_eq!(
            find_quality_variant(&standard_only, (1080, None, true)).map(|v| v.id),
            Some(2),
            "falls back to standard 1080p if Premium is no longer offered"
        );
    }

    #[test]
    fn js_bridge_keeps_auto_codecs_and_exports_premium_variant_fields() {
        let bridge = include_str!("../../js/youtube-bridge.js");
        assert!(
            bridge.contains(&format!(
                "export const API_VERSION = {TUBE_BRIDGE_API_VERSION};"
            )),
            "JS API_VERSION must match TUBE_BRIDGE_API_VERSION"
        );
        for token in [
            "dontChooseCodecs",
            "videoLabel",
            "originalVideoId",
            "isPremium",
            "PREMIUM_VIDEO_ITAGS",
        ] {
            assert!(bridge.contains(token), "bridge missing {token}");
        }
    }
}
