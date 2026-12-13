//! `wasm-bindgen` declarations for `/js/player-bridge.js`.
//!
//! Only compiled for `wasm32`; native unit tests exercise the pure Rust helpers in the sibling
//! modules directly.

#![cfg(target_arch = "wasm32")]

use js_sys::{Array, Function, Promise};
use wasm_bindgen::prelude::*;
use web_sys::{HtmlCanvasElement, HtmlElement, HtmlVideoElement};

#[wasm_bindgen(module = "/js/player-bridge.js")]
extern "C" {
    // ----- capabilities -----
    #[wasm_bindgen(js_name = hasMediaSource)]
    pub fn has_media_source() -> bool;

    #[wasm_bindgen(js_name = hasManagedMediaSource)]
    pub fn has_managed_media_source() -> bool;

    #[wasm_bindgen(js_name = mseIsTypeSupported)]
    pub fn mse_is_type_supported(mime: &str) -> bool;

    #[wasm_bindgen(js_name = hasAudioTracks)]
    pub fn has_audio_tracks(video: &HtmlVideoElement) -> bool;

    #[wasm_bindgen(js_name = listNativeAudioTracksJson)]
    pub fn list_native_audio_tracks_json(video: &HtmlVideoElement) -> String;

    #[wasm_bindgen(js_name = selectNativeAudioTrack)]
    pub fn select_native_audio_track(
        video: &HtmlVideoElement,
        ordinal: i32,
        expected_count: usize,
    ) -> bool;

    #[wasm_bindgen(js_name = decodingInfoSupported)]
    pub fn decoding_info_supported(configs_json: &str, timeout_ms: u32) -> Promise;

    #[wasm_bindgen(js_name = getUaChInfoJson)]
    pub fn get_ua_ch_info_json() -> String;

    #[wasm_bindgen(js_name = maxTouchPoints)]
    pub fn max_touch_points() -> f64;

    #[wasm_bindgen(js_name = hasWebAssembly)]
    pub fn has_web_assembly() -> bool;

    #[wasm_bindgen(js_name = hasOffscreenCanvas)]
    pub fn has_offscreen_canvas() -> bool;

    // ----- hls.js -----
    #[wasm_bindgen(js_name = preloadHlsModule)]
    pub fn preload_hls_module();

    #[wasm_bindgen(js_name = attachHls)]
    #[allow(clippy::too_many_arguments)]
    pub fn attach_hls(
        video: &HtmlVideoElement,
        url: &str,
        start_position: f64,
        is_live: bool,
        initial_bandwidth_bps: f64,
        is_current: &Function,
        on_manifest_parsed: &Function,
        on_level_switched: &Function,
        on_bandwidth: &Function,
        on_error: &Function,
    ) -> Promise;

    #[wasm_bindgen(js_name = hlsLoadSource)]
    pub fn hls_load_source(hls: &JsValue, url: &str);

    #[wasm_bindgen(js_name = hlsStartLoad)]
    pub fn hls_start_load(hls: &JsValue);

    #[wasm_bindgen(js_name = hlsRecoverMediaError)]
    pub fn hls_recover_media_error(hls: &JsValue);

    #[wasm_bindgen(js_name = hlsSwapAudioCodec)]
    pub fn hls_swap_audio_codec(hls: &JsValue);

    #[wasm_bindgen(js_name = hlsLiveSyncPosition)]
    pub fn hls_live_sync_position(hls: &JsValue) -> f64;

    #[wasm_bindgen(js_name = destroyHls)]
    pub fn destroy_hls(hls: &JsValue);

    // ----- jassub -----
    #[wasm_bindgen(js_name = replaceCanvas)]
    pub fn replace_canvas(canvas: &HtmlCanvasElement) -> Option<HtmlCanvasElement>;

    #[wasm_bindgen(js_name = createJassub)]
    pub fn create_jassub(
        video: &HtmlVideoElement,
        canvas: &HtmlCanvasElement,
        sub_url: &str,
        fonts_json: &str,
        time_offset: f64,
        is_current: &Function,
    ) -> Promise;

    #[wasm_bindgen(js_name = jassubCanvas)]
    pub fn jassub_canvas(handle: &JsValue) -> Option<HtmlCanvasElement>;

    #[wasm_bindgen(js_name = extractReplacementCanvas)]
    pub fn extract_replacement_canvas(err: &JsValue) -> Option<HtmlCanvasElement>;

    #[wasm_bindgen(js_name = setJassubTimeOffset)]
    pub fn set_jassub_time_offset(handle: &JsValue, time_offset: f64);

    #[wasm_bindgen(js_name = resizeJassub)]
    pub fn resize_jassub(
        handle: &JsValue,
        force_repaint: bool,
        left: f64,
        top: f64,
        width: f64,
        height: f64,
    );

    #[wasm_bindgen(js_name = destroyJassub)]
    pub fn destroy_jassub(handle: &JsValue) -> Option<HtmlCanvasElement>;

    // ----- libbitsub -----
    #[wasm_bindgen(js_name = createBitmapSubtitle)]
    #[allow(clippy::too_many_arguments)]
    pub fn create_bitmap_subtitle(
        format: &str,
        video: &HtmlVideoElement,
        canvas: &HtmlCanvasElement,
        sub_url: &str,
        time_offset: f64,
        is_current: &Function,
        on_loaded: &Function,
        on_error: &Function,
    ) -> Promise;

    #[wasm_bindgen(js_name = setBitmapTimeOffset)]
    pub fn set_bitmap_time_offset(handle: &JsValue, time_offset: f64);

    #[wasm_bindgen(js_name = destroyBitmapSubtitle)]
    pub fn destroy_bitmap_subtitle(handle: &JsValue) -> Option<HtmlCanvasElement>;

    // ----- iOS native fullscreen <track> -----
    #[wasm_bindgen(js_name = setIosTextTrack)]
    pub fn set_ios_text_track(
        video: &HtmlVideoElement,
        vtt_url: &str,
        label: &str,
        srclang: &str,
        showing: bool,
    );

    #[wasm_bindgen(js_name = updateIosTextTrackVisibility)]
    pub fn update_ios_text_track_visibility(video: &HtmlVideoElement, showing: bool);

    #[wasm_bindgen(js_name = clearIosTextTracks)]
    pub fn clear_ios_text_tracks(video: &HtmlVideoElement);

    // ----- media / network helpers -----
    #[wasm_bindgen(js_name = playVideo)]
    pub fn play_video(video: &HtmlVideoElement) -> Promise;

    #[wasm_bindgen(js_name = sendStopBeacon)]
    pub fn send_stop_beacon(url: &str, json_body: &str) -> bool;

    #[wasm_bindgen(js_name = streamBitrateProbe)]
    pub fn stream_bitrate_probe(url: &str, max_bps: f64, safety_factor: f64) -> Promise;

    #[wasm_bindgen(js_name = readNavigatorDownlinkBps)]
    pub fn read_navigator_downlink_bps() -> f64;

    #[wasm_bindgen(js_name = probeMediaErrorJson)]
    pub fn probe_media_error_json(url: &str) -> Promise;

    #[wasm_bindgen(js_name = detachVideoElement)]
    pub fn detach_video_element(video: &HtmlVideoElement);

    #[wasm_bindgen(js_name = setDisableRemotePlayback)]
    pub fn set_disable_remote_playback(video: &HtmlVideoElement, disabled: bool);

    #[wasm_bindgen(js_name = readPlaybackQuality)]
    pub fn read_playback_quality(video: &HtmlVideoElement) -> Array;

    // ----- Media Session / wake lock / fullscreen / PiP / AirPlay -----
    #[wasm_bindgen(js_name = setMediaSessionMetadata)]
    pub fn set_media_session_metadata(title: &str, artist: &str, album: &str, artwork_url: &str);

    #[wasm_bindgen(js_name = setMediaSessionPlaybackState)]
    pub fn set_media_session_playback_state(state: &str);

    #[wasm_bindgen(js_name = setMediaSessionPositionState)]
    pub fn set_media_session_position_state(duration: f64, playback_rate: f64, position: f64);

    #[wasm_bindgen(js_name = setMediaSessionHandlers)]
    #[allow(clippy::too_many_arguments)]
    pub fn set_media_session_handlers(
        on_play: &Function,
        on_pause: &Function,
        on_seek_backward: &Function,
        on_seek_forward: &Function,
        on_seek_to: &Function,
        on_previous: &Function,
        on_next: &Function,
        on_stop: &Function,
    );

    #[wasm_bindgen(js_name = clearMediaSession)]
    pub fn clear_media_session();

    #[wasm_bindgen(js_name = requestWakeLock)]
    pub fn request_wake_lock() -> Promise;

    #[wasm_bindgen(js_name = releaseWakeLock)]
    pub fn release_wake_lock();

    #[wasm_bindgen(js_name = isPipSupported)]
    pub fn is_pip_supported(video: &HtmlVideoElement) -> bool;

    #[wasm_bindgen(js_name = isInPip)]
    pub fn is_in_pip(video: &HtmlVideoElement) -> bool;

    #[wasm_bindgen(js_name = requestPip)]
    pub fn request_pip(video: &HtmlVideoElement);

    #[wasm_bindgen(js_name = exitPip)]
    pub fn exit_pip();

    #[wasm_bindgen(js_name = webkitEnterFullscreen)]
    pub fn webkit_enter_fullscreen(video: &HtmlVideoElement) -> bool;

    #[wasm_bindgen(js_name = webkitExitFullscreen)]
    pub fn webkit_exit_fullscreen(video: &HtmlVideoElement) -> bool;

    #[wasm_bindgen(js_name = isWebkitDisplayingFullscreen)]
    pub fn is_webkit_displaying_fullscreen(video: &HtmlVideoElement) -> bool;

    #[wasm_bindgen(js_name = lockLandscape)]
    pub fn lock_landscape();

    #[wasm_bindgen(js_name = unlockOrientation)]
    pub fn unlock_orientation();

    #[wasm_bindgen(js_name = attachAirplayListener)]
    pub fn attach_airplay_listener(video: &HtmlVideoElement, on_available: &Function) -> JsValue;

    #[wasm_bindgen(js_name = disposeCallback)]
    pub fn dispose_callback(cb: &JsValue);

    #[wasm_bindgen(js_name = showAirplayPicker)]
    pub fn show_airplay_picker(video: &HtmlVideoElement);

    // ----- mounted-root inspection/command facade -----
    #[wasm_bindgen(js_name = setElementControllerApi)]
    pub fn set_element_controller_api(root: &HtmlElement, api: &JsValue);

    #[wasm_bindgen(js_name = clearElementControllerApi)]
    pub fn clear_element_controller_api(root: &HtmlElement);
}
