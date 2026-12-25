//! Rust <-> JS bridge bindings for `/js/music-bridge.js`.

use crate::playback_arbiter::MediaSessionLease;
use web_sys::HtmlAudioElement;

#[cfg(target_arch = "wasm32")]
mod ffi {
    use wasm_bindgen::prelude::*;
    use web_sys::HtmlAudioElement;

    #[wasm_bindgen(module = "/js/music-bridge.js")]
    extern "C" {
        #[wasm_bindgen(js_name = "apiVersion")]
        pub fn api_version() -> u32;

        #[wasm_bindgen(js_name = "isAppleMobile")]
        pub fn is_apple_mobile() -> bool;

        #[wasm_bindgen(js_name = "initMusicEngine")]
        #[allow(clippy::too_many_arguments)]
        pub fn init_music_engine(
            deck_a: &HtmlAudioElement,
            deck_b: Option<&HtmlAudioElement>,
            on_play: &js_sys::Function,
            on_playing: &js_sys::Function,
            on_pause: &js_sys::Function,
            on_waiting: &js_sys::Function,
            on_time_update: &js_sys::Function,
            on_ended: &js_sys::Function,
            on_error: &js_sys::Function,
            on_autoplay_blocked: &js_sys::Function,
            on_deck_transition: &js_sys::Function,
            on_wake_from_sleep: &js_sys::Function,
        ) -> bool;

        #[wasm_bindgen(js_name = "destroyMusicEngine")]
        pub fn destroy_music_engine();

        #[wasm_bindgen(js_name = "unlockAudioForGesture")]
        pub fn unlock_audio_for_gesture(will_replace_src: bool);

        #[wasm_bindgen(js_name = "engineLoadTrack")]
        #[allow(clippy::too_many_arguments)]
        pub fn engine_load_track(
            url: &str,
            track_ref: &str,
            entry_id: &str,
            start_pos_secs: f64,
            loudness_centi_db: f64,
            has_loudness: bool,
            autoplay: bool,
            playback_rate: f64,
        );

        #[wasm_bindgen(js_name = "enginePlay")]
        pub fn engine_play() -> bool;

        #[wasm_bindgen(js_name = "enginePause")]
        pub fn engine_pause();

        #[wasm_bindgen(js_name = "engineActiveEntryId")]
        pub fn engine_active_entry_id() -> String;

        #[wasm_bindgen(js_name = "engineCurrentTimeMs")]
        pub fn engine_current_time_ms() -> f64;

        #[wasm_bindgen(js_name = "engineLastTransitionOutMs")]
        pub fn engine_last_transition_out_ms() -> f64;

        #[wasm_bindgen(js_name = "engineFadeOutAndPause")]
        pub fn engine_fade_out_and_pause(fade_ms: f64);

        #[wasm_bindgen(js_name = "engineSeek")]
        pub fn engine_seek(pos_secs: f64);

        #[wasm_bindgen(js_name = "engineStopAndClear")]
        pub fn engine_stop_and_clear();

        #[wasm_bindgen(js_name = "enginePreloadNext")]
        pub fn engine_preload_next(
            url: &str,
            track_ref: &str,
            entry_id: &str,
            loudness_centi_db: f64,
            has_loudness: bool,
        );

        #[wasm_bindgen(js_name = "engineClearPreload")]
        pub fn engine_clear_preload();

        #[wasm_bindgen(js_name = "engineHasLoadedTrack")]
        pub fn engine_has_loaded_track(track_ref: &str) -> bool;

        #[wasm_bindgen(js_name = "engineSetVolume")]
        pub fn engine_set_volume(volume: f64, muted: bool);

        #[wasm_bindgen(js_name = "engineSetPlaybackRate")]
        pub fn engine_set_playback_rate(rate: f64);

        #[wasm_bindgen(js_name = "engineSetAudioPrefs")]
        pub fn engine_set_audio_prefs(
            crossfade_ms: f64,
            gapless: bool,
            sound_check: bool,
            eq_enabled: bool,
            eq_bands_csv: &str,
            in_party: bool,
        );

        #[wasm_bindgen(js_name = "engineMetricsJson")]
        pub fn engine_metrics_json() -> String;

        #[wasm_bindgen(js_name = "probeStreamStatus")]
        pub fn probe_stream_status(url: &str) -> js_sys::Promise;

        #[wasm_bindgen(js_name = "sendMusicBeacon")]
        pub fn send_music_beacon(url: &str, json_body: &str) -> bool;

        #[wasm_bindgen(js_name = "sendMusicKeepalivePut")]
        pub fn send_music_keepalive_put(url: &str, json_body: &str);

        #[wasm_bindgen(js_name = "setMusicMediaSession")]
        #[allow(clippy::too_many_arguments)]
        pub fn set_music_media_session(
            title: &str,
            artist: &str,
            album: &str,
            artwork_url: &str,
            artwork_thumb_url: &str,
            on_play: &js_sys::Function,
            on_pause: &js_sys::Function,
            on_prev: &JsValue,
            on_next: &JsValue,
            on_seek_to: &js_sys::Function,
        );

        #[wasm_bindgen(js_name = "setMusicPlaybackState")]
        pub fn set_music_playback_state(state: &str);

        #[wasm_bindgen(js_name = "updateMusicPositionState")]
        pub fn update_music_position_state(duration: f64, playback_rate: f64, position: f64);

        #[wasm_bindgen(js_name = "clearMusicMediaSession")]
        pub fn clear_music_media_session();

        #[wasm_bindgen(js_name = "clearMusicStorageKeys")]
        pub fn clear_music_storage_keys();

        #[wasm_bindgen(js_name = "imagePixels")]
        pub fn image_pixels(img: &web_sys::HtmlImageElement) -> Vec<u8>;
    }
}

pub fn api_version() -> u32 {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::api_version()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        2
    }
}

pub fn is_apple_mobile() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::is_apple_mobile()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

pub fn unlock_audio_for_gesture(will_replace_src: bool) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::unlock_audio_for_gesture(will_replace_src);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = will_replace_src;
    }
}

#[allow(clippy::too_many_arguments)]
pub fn engine_load_track(
    url: &str,
    track_ref: &str,
    entry_id: &str,
    start_pos_secs: f64,
    loudness_centi_db: Option<i32>,
    autoplay: bool,
    playback_rate: f64,
) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_load_track(
            url,
            track_ref,
            entry_id,
            start_pos_secs,
            loudness_centi_db.map(f64::from).unwrap_or(0.0),
            loudness_centi_db.is_some(),
            autoplay,
            playback_rate,
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (
            url,
            track_ref,
            entry_id,
            start_pos_secs,
            loudness_centi_db,
            autoplay,
            playback_rate,
        );
    }
}

pub fn engine_play() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_play()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

pub fn engine_pause() {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_pause();
    }
}

pub fn engine_active_entry_id() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        let id = ffi::engine_active_entry_id();
        (!id.is_empty()).then_some(id)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

pub fn engine_current_time_ms() -> Option<u64> {
    #[cfg(target_arch = "wasm32")]
    {
        let ms = ffi::engine_current_time_ms();
        (ms.is_finite() && ms >= 0.0).then_some(ms.round() as u64)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

pub fn engine_last_transition_out_ms() -> Option<u64> {
    #[cfg(target_arch = "wasm32")]
    {
        let ms = ffi::engine_last_transition_out_ms();
        (ms.is_finite() && ms >= 0.0).then_some(ms.round() as u64)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

pub fn engine_fade_out_and_pause(fade_ms: u32) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_fade_out_and_pause(f64::from(fade_ms));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = fade_ms;
    }
}

pub fn engine_seek(pos_secs: f64) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_seek(pos_secs);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = pos_secs;
    }
}

pub fn engine_stop_and_clear() {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_stop_and_clear();
    }
}

pub fn engine_preload_next(
    url: &str,
    track_ref: &str,
    entry_id: &str,
    loudness_centi_db: Option<i32>,
) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_preload_next(
            url,
            track_ref,
            entry_id,
            loudness_centi_db.map(f64::from).unwrap_or(0.0),
            loudness_centi_db.is_some(),
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (url, track_ref, entry_id, loudness_centi_db);
    }
}

pub fn engine_clear_preload() {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_clear_preload();
    }
}

pub fn engine_has_loaded_track(track_ref: &str) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_has_loaded_track(track_ref)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = track_ref;
        false
    }
}

pub fn engine_set_volume(volume: f64, muted: bool) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_set_volume(volume, muted);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (volume, muted);
    }
}

pub fn engine_set_playback_rate(rate: f64) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_set_playback_rate(rate);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = rate;
    }
}

pub fn engine_set_audio_prefs(
    crossfade_ms: u16,
    gapless: bool,
    sound_check: bool,
    eq_enabled: bool,
    eq_bands_csv: &str,
    in_party: bool,
) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_set_audio_prefs(
            f64::from(crossfade_ms),
            gapless,
            sound_check,
            eq_enabled,
            eq_bands_csv,
            in_party,
        );
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (
            crossfade_ms,
            gapless,
            sound_check,
            eq_enabled,
            eq_bands_csv,
            in_party,
        );
    }
}

pub fn engine_metrics_json() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::engine_metrics_json()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        "{}".to_string()
    }
}

/// Probes a stream URL with a 1-byte Range GET to detect 410/403 expiry vs network failures.
pub async fn probe_stream_status(url: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let promise = ffi::probe_stream_status(url);
        wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| "network".to_string())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = url;
        "network".to_string()
    }
}

/// Sends a POST JSON beacon on unload (`navigator.sendBeacon` + keepalive fetch fallback).
pub fn send_music_beacon(url: &str, json_body: &str) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::send_music_beacon(url, json_body)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (url, json_body);
        false
    }
}

/// Persists JSON state on unload via keepalive PUT.
pub fn send_music_keepalive_put(url: &str, json_body: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::send_music_keepalive_put(url, json_body);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (url, json_body);
    }
}

pub fn clear_music_storage_keys() {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::clear_music_storage_keys();
    }
}

pub fn clear_music_media_session() {
    #[cfg(target_arch = "wasm32")]
    {
        ffi::clear_music_media_session();
    }
}

/// RGBA pixels of a loaded same-origin image, scaled down to 16x16; empty if it cannot be read.
#[cfg(target_arch = "wasm32")]
pub fn image_pixels(img: &web_sys::HtmlImageElement) -> Vec<u8> {
    ffi::image_pixels(img)
}

/// Callbacks delivered from the JS dual-deck audio engine into `MusicUiContext`.
/// Every deck callback carries its `entry_id` so stale events from an outgoing deck are ignored.
pub struct MusicEngineCallbacks {
    pub on_play: Box<dyn FnMut(String)>,
    pub on_playing: Box<dyn FnMut(String)>,
    pub on_pause: Box<dyn FnMut(String, bool)>,
    pub on_waiting: Box<dyn FnMut(String)>,
    pub on_time_update: Box<dyn FnMut(String, f64, f64)>,
    pub on_ended: Box<dyn FnMut(String)>,
    pub on_error: Box<dyn FnMut(String, u32, String)>,
    pub on_autoplay_blocked: Box<dyn FnMut(String)>,
    pub on_deck_transition: Box<dyn FnMut(String, String, String)>,
    pub on_wake_from_sleep: Box<dyn FnMut(bool)>,
}

#[cfg(target_arch = "wasm32")]
struct EngineClosures {
    _on_play: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
    _on_playing: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
    _on_pause: wasm_bindgen::closure::Closure<dyn FnMut(String, bool)>,
    _on_waiting: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
    _on_time_update: wasm_bindgen::closure::Closure<dyn FnMut(String, f64, f64)>,
    _on_ended: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
    _on_error: wasm_bindgen::closure::Closure<dyn FnMut(String, u32, String)>,
    _on_autoplay_blocked: wasm_bindgen::closure::Closure<dyn FnMut(String)>,
    _on_deck_transition: wasm_bindgen::closure::Closure<dyn FnMut(String, String, String)>,
    _on_wake_from_sleep: wasm_bindgen::closure::Closure<dyn FnMut(bool)>,
}

/// RAII handle owning the JS audio engine listeners and Rust closures for `<MusicPlayerHost/>`.
pub struct MusicEngineHandle {
    #[cfg(target_arch = "wasm32")]
    _closures: EngineClosures,
}

impl MusicEngineHandle {
    pub fn mount(
        deck_a: &HtmlAudioElement,
        deck_b: Option<&HtmlAudioElement>,
        callbacks: MusicEngineCallbacks,
    ) -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::closure::Closure;
            use wasm_bindgen::JsCast;

            let closures = EngineClosures {
                _on_play: Closure::wrap(callbacks.on_play),
                _on_playing: Closure::wrap(callbacks.on_playing),
                _on_pause: Closure::wrap(callbacks.on_pause),
                _on_waiting: Closure::wrap(callbacks.on_waiting),
                _on_time_update: Closure::wrap(callbacks.on_time_update),
                _on_ended: Closure::wrap(callbacks.on_ended),
                _on_error: Closure::wrap(callbacks.on_error),
                _on_autoplay_blocked: Closure::wrap(callbacks.on_autoplay_blocked),
                _on_deck_transition: Closure::wrap(callbacks.on_deck_transition),
                _on_wake_from_sleep: Closure::wrap(callbacks.on_wake_from_sleep),
            };
            fn to_fn<T: ?Sized>(c: &Closure<T>) -> &js_sys::Function {
                c.as_ref().unchecked_ref::<js_sys::Function>()
            }
            ffi::init_music_engine(
                deck_a,
                deck_b,
                to_fn(&closures._on_play),
                to_fn(&closures._on_playing),
                to_fn(&closures._on_pause),
                to_fn(&closures._on_waiting),
                to_fn(&closures._on_time_update),
                to_fn(&closures._on_ended),
                to_fn(&closures._on_error),
                to_fn(&closures._on_autoplay_blocked),
                to_fn(&closures._on_deck_transition),
                to_fn(&closures._on_wake_from_sleep),
            );
            Self {
                _closures: closures,
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (deck_a, deck_b, callbacks);
            Self {}
        }
    }
}

impl Drop for MusicEngineHandle {
    fn drop(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            ffi::destroy_music_engine();
        }
    }
}

pub struct MusicMediaSessionHandlers {
    pub on_play: Box<dyn FnMut()>,
    pub on_pause: Box<dyn FnMut()>,
    pub on_prev: Option<Box<dyn FnMut()>>,
    pub on_next: Option<Box<dyn FnMut()>>,
    pub on_seek_to: Box<dyn FnMut(f64)>,
}

#[cfg(target_arch = "wasm32")]
struct MediaSessionClosures {
    _on_play: wasm_bindgen::closure::Closure<dyn FnMut()>,
    _on_pause: wasm_bindgen::closure::Closure<dyn FnMut()>,
    _on_prev: Option<wasm_bindgen::closure::Closure<dyn FnMut()>>,
    _on_next: Option<wasm_bindgen::closure::Closure<dyn FnMut()>>,
    _on_seek_to: wasm_bindgen::closure::Closure<dyn FnMut(f64)>,
}

/// Active Music `navigator.mediaSession` handle guarded by a [`MediaSessionLease`].
pub struct MusicMediaSession {
    lease: MediaSessionLease,
    #[cfg(target_arch = "wasm32")]
    _closures: MediaSessionClosures,
}

impl MusicMediaSession {
    pub fn install(
        lease: MediaSessionLease,
        title: &str,
        artist: &str,
        album: &str,
        artwork_url: &str,
        artwork_thumb_url: &str,
        handlers: MusicMediaSessionHandlers,
    ) -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::closure::Closure;
            use wasm_bindgen::{JsCast, JsValue};

            let closures = MediaSessionClosures {
                _on_play: Closure::wrap(handlers.on_play),
                _on_pause: Closure::wrap(handlers.on_pause),
                _on_prev: handlers.on_prev.map(Closure::wrap),
                _on_next: handlers.on_next.map(Closure::wrap),
                _on_seek_to: Closure::wrap(handlers.on_seek_to),
            };
            fn to_fn<T: ?Sized>(c: &Closure<T>) -> &js_sys::Function {
                c.as_ref().unchecked_ref::<js_sys::Function>()
            }
            let opt_fn = |c: &Option<Closure<dyn FnMut()>>| -> JsValue {
                c.as_ref()
                    .map(|cl| JsValue::from(to_fn(cl).clone()))
                    .unwrap_or(JsValue::UNDEFINED)
            };
            lease.if_current(|| {
                ffi::set_music_media_session(
                    title,
                    artist,
                    album,
                    artwork_url,
                    artwork_thumb_url,
                    to_fn(&closures._on_play),
                    to_fn(&closures._on_pause),
                    &opt_fn(&closures._on_prev),
                    &opt_fn(&closures._on_next),
                    to_fn(&closures._on_seek_to),
                );
            });
            Self {
                lease,
                _closures: closures,
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (
                title,
                artist,
                album,
                artwork_url,
                artwork_thumb_url,
                handlers,
            );
            Self { lease }
        }
    }

    pub fn is_current(&self) -> bool {
        self.lease.is_current()
    }

    pub fn set_playback_state(&self, state: &str) {
        self.lease.if_current(|| {
            #[cfg(target_arch = "wasm32")]
            ffi::set_music_playback_state(state);
            #[cfg(not(target_arch = "wasm32"))]
            let _ = state;
        });
    }

    pub fn update_position(&self, duration: f64, playback_rate: f64, position: f64) {
        self.lease.if_current(|| {
            #[cfg(target_arch = "wasm32")]
            ffi::update_music_position_state(duration, playback_rate, position);
            #[cfg(not(target_arch = "wasm32"))]
            let _ = (duration, playback_rate, position);
        });
    }

    /// Clears `navigator.mediaSession` only if this session still owns the lease.
    pub fn clear(self) {
        self.lease.release_and_clear(clear_music_media_session);
    }
}
