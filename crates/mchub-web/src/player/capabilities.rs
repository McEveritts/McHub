//! Browser media capability probe (§7.1). Cached in memory and `sessionStorage`.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
#[cfg(target_arch = "wasm32")]
use std::collections::HashMap;

#[cfg(target_arch = "wasm32")]
use futures::channel::oneshot;
#[cfg(target_arch = "wasm32")]
use mchub_models::CodecHdrSupport;
use mchub_models::{
    AudioCodecSupport, ClientBrowserFamily, ClientMediaCapabilities, ContainerSupport, HlsSupport,
    SubtitleRendererSupport, VideoCodecSupport,
};
use serde::{Deserialize, Serialize};

pub const CAPS_STORAGE_KEY: &str = "mchub_player_caps_v1";

#[cfg(target_arch = "wasm32")]
const DECODING_INFO_TIMEOUT_MS: u32 = 300;

#[cfg(target_arch = "wasm32")]
thread_local! {
    static CACHED_CAPS: RefCell<Option<ClientMediaCapabilities>> = const { RefCell::new(None) };
    static IN_FLIGHT_CAPS: RefCell<Option<Vec<oneshot::Sender<ClientMediaCapabilities>>>> =
        const { RefCell::new(None) };
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct CachedCapabilities {
    user_agent: String,
    caps: ClientMediaCapabilities,
}

pub(crate) fn parse_cached_caps(
    raw: Option<&str>,
    expected_ua: &str,
) -> Option<ClientMediaCapabilities> {
    if expected_ua.is_empty() {
        return None;
    }
    let entry = serde_json::from_str::<CachedCapabilities>(raw?).ok()?;
    if entry.user_agent != expected_ua {
        return None;
    }
    Some(entry.caps)
}

pub(crate) fn format_cached_caps(
    user_agent: &str,
    caps: &ClientMediaCapabilities,
) -> Option<String> {
    if user_agent.is_empty() {
        return None;
    }
    serde_json::to_string(&CachedCapabilities {
        user_agent: user_agent.to_string(),
        caps: caps.clone(),
    })
    .ok()
}

/// Pure snapshot of raw DOM/navigator probe outputs so mapping rules can be unit-tested natively.
#[derive(Clone, Debug, Default)]
pub(crate) struct BrowserProbeInput {
    pub user_agent: String,
    pub ua_brands: Vec<String>,
    pub ua_mobile: bool,
    pub max_touch_points: u32,
    pub has_media_source: bool,
    pub has_managed_media_source: bool,
    pub has_audio_tracks: bool,
    pub has_wasm: bool,
    pub has_offscreen_canvas: bool,
    pub can_play_native_hls: bool,
    pub can_play_mp4: bool,
    pub can_play_webm: bool,
    pub can_play_mkv: bool,
    pub can_play_mov: bool,
    pub video: VideoCodecSupport,
    pub audio: AudioCodecSupport,
    pub hls_mse_fmp4: bool,
    pub hls_h264: bool,
    pub hls_hevc: bool,
    pub hls_av1: bool,
    pub hls_aac: bool,
    pub hls_mp3: bool,
    pub hls_ac3: bool,
    pub hls_eac3: bool,
    pub hls_opus: bool,
    pub hls_flac: bool,
}

pub(crate) fn detect_browser_family(ua: &str, brands: &[String]) -> ClientBrowserFamily {
    let ua_lower = ua.to_ascii_lowercase();
    // On iOS/iPadOS every browser uses WebKit's media pipeline (CriOS, FxiOS, EdgiOS included).
    if ua_lower.contains("iphone") || ua_lower.contains("ipad") || ua_lower.contains("ipod") {
        return ClientBrowserFamily::Safari;
    }
    for brand in brands {
        let b = brand.to_ascii_lowercase();
        if b.contains("chromium")
            || b.contains("google chrome")
            || b.contains("microsoft edge")
            || b.contains("opera")
            || b.contains("brave")
        {
            return ClientBrowserFamily::Chromium;
        }
    }
    if ua_lower.contains("firefox") || ua_lower.contains("fxios") {
        return ClientBrowserFamily::Firefox;
    }
    if ua_lower.contains("chrome")
        || ua_lower.contains("chromium")
        || ua_lower.contains("crios")
        || ua_lower.contains("edg/")
        || ua_lower.contains("opr/")
    {
        return ClientBrowserFamily::Chromium;
    }
    if ua_lower.contains("safari") || ua_lower.contains("applewebkit") {
        return ClientBrowserFamily::Safari;
    }
    ClientBrowserFamily::Other
}

pub(crate) fn build_capabilities(input: &BrowserProbeInput) -> ClientMediaCapabilities {
    let ua_lower = input.user_agent.to_ascii_lowercase();
    let is_ios = ua_lower.contains("iphone")
        || ua_lower.contains("ipad")
        || ua_lower.contains("ipod")
        || (ua_lower.contains("macintosh") && input.max_touch_points > 1);
    let is_android = ua_lower.contains("android");
    let is_tv = ua_lower.contains("appletv")
        || ua_lower.contains("roku")
        || ua_lower.contains("android tv")
        || ua_lower.contains("googletv")
        || ua_lower.contains("smart-tv")
        || ua_lower.contains("tizen")
        || ua_lower.contains("webos")
        || ua_lower.contains("aft");
    let is_mobile = input.ua_mobile || is_ios || is_android || ua_lower.contains("mobile");
    let browser = if is_ios {
        ClientBrowserFamily::Safari
    } else {
        detect_browser_family(&input.user_agent, &input.ua_brands)
    };

    let mse = input.has_media_source || input.has_managed_media_source;
    let managed_mse = !input.has_media_source && input.has_managed_media_source;

    // §7.1: native HLS is true only on Safari/iOS (WebKit), never on Chromium (desktop Chrome
    // returns "maybe" for `application/vnd.apple.mpegurl`).
    let native_hls = browser == ClientBrowserFamily::Safari && input.can_play_native_hls;
    let native_hls_fmp4 = native_hls;

    // §7.1: MKV direct play is enabled only on Chromium when `canPlayType('video/x-matroska')`
    // is non-empty.
    let containers = ContainerSupport {
        mp4: input.can_play_mp4,
        webm: input.can_play_webm,
        mkv: browser == ClientBrowserFamily::Chromium && input.can_play_mkv,
        mov: input.can_play_mov,
        ts: false,
    };

    // §7.1: 6 channels when E-AC-3/AC-3 is supported or on desktop, otherwise 2.
    let max_audio_channels = if input.audio.eac3 || input.audio.ac3 || !is_mobile {
        6
    } else {
        2
    };

    let hls = HlsSupport {
        mse_fmp4: mse && input.hls_mse_fmp4,
        // hls.js transmuxes MPEG-TS segments to fMP4 inside its worker before appending to MSE.
        mse_ts: mse && input.hls_mse_fmp4,
        h264: input.hls_h264,
        hevc: input.hls_hevc,
        av1: input.hls_av1,
        aac: input.hls_aac,
        mp3: input.hls_mp3,
        ac3: input.hls_ac3,
        eac3: input.hls_eac3,
        opus: input.hls_opus,
        flac: input.hls_flac,
    };

    ClientMediaCapabilities {
        browser,
        is_mobile,
        is_ios,
        is_android,
        is_tv,
        mse,
        managed_mse,
        native_hls,
        native_hls_fmp4,
        max_audio_channels,
        max_video_width: None,
        video: input.video.clone(),
        audio: input.audio.clone(),
        containers,
        hls,
        secondary_audio: input.has_audio_tracks,
        subtitles: SubtitleRendererSupport {
            text: true,
            ass: input.has_wasm && input.has_offscreen_canvas,
            pgs: input.has_wasm,
            vobsub: input.has_wasm,
            dvb: input.has_wasm,
        },
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(serde::Deserialize, Default)]
struct UaChInfo {
    #[serde(default)]
    brands: Vec<String>,
    #[serde(default)]
    mobile: bool,
}

#[cfg(target_arch = "wasm32")]
struct CanPlayMemo<'a> {
    video: &'a web_sys::HtmlVideoElement,
    results: HashMap<&'static str, String>,
}

#[cfg(target_arch = "wasm32")]
impl<'a> CanPlayMemo<'a> {
    fn new(video: &'a web_sys::HtmlVideoElement) -> Self {
        Self {
            video,
            results: HashMap::with_capacity(48),
        }
    }

    fn query(&mut self, mime: &'static str) -> &str {
        self.results
            .entry(mime)
            .or_insert_with(|| self.video.can_play_type(mime))
    }

    fn can_play(&mut self, mime: &'static str) -> bool {
        !self.query(mime).is_empty()
    }

    fn can_play_probably(&mut self, mime: &'static str) -> bool {
        self.query(mime) == "probably"
    }
}

#[cfg(target_arch = "wasm32")]
fn highest_supported_level<F: FnMut(&'static str) -> bool>(
    probes: &[(&'static str, u16)],
    mut check: F,
) -> u16 {
    for &(mime, level) in probes {
        if check(mime) {
            return level;
        }
    }
    0
}

#[cfg(target_arch = "wasm32")]
async fn probe_hdr_and_dv(
    can_play: &mut CanPlayMemo<'_>,
    hevc_main10_hvc1: bool,
    video: &mut VideoCodecSupport,
) {
    let make_cfg = |content_type: &str, transfer: &str, hdr_meta: Option<&str>| {
        let mut video_obj = serde_json::json!({
            "contentType": content_type,
            "width": 1920,
            "height": 1080,
            "bitrate": 10_000_000,
            "framerate": 24,
            "colorGamut": "rec2020",
            "transferFunction": transfer,
        });
        if let Some(meta) = hdr_meta {
            video_obj["hdrMetadataType"] = serde_json::Value::String(meta.to_string());
        }
        serde_json::json!({
            "type": "file",
            "video": video_obj,
        })
    };

    let hevc_main10_ct = if hevc_main10_hvc1 {
        r#"video/mp4; codecs="hvc1.2.4.L120.B0""#
    } else {
        r#"video/mp4; codecs="hev1.2.4.L120.B0""#
    };

    let dvh1_p5 = video.hevc && can_play.can_play(r#"video/mp4; codecs="dvh1.05.06""#);
    let dvh1_p8 = video.hevc && can_play.can_play(r#"video/mp4; codecs="dvh1.08.06""#);
    let dav1_p10 = video.av1 && can_play.can_play(r#"video/mp4; codecs="dav1.10.08""#);

    let candidates: [(u8, &str, &str, Option<&str>, bool); 12] = [
        (
            0,
            hevc_main10_ct,
            "pq",
            Some("smpteSt2086"),
            video.hevc_main10,
        ),
        (
            1,
            r#"video/mp4; codecs="av01.0.08M.10""#,
            "pq",
            Some("smpteSt2086"),
            video.av1_main10,
        ),
        (
            2,
            r#"video/mp4; codecs="vp09.02.41.10""#,
            "pq",
            Some("smpteSt2086"),
            video.vp9_profile2,
        ),
        (
            3,
            hevc_main10_ct,
            "pq",
            Some("smpteSt2094-40"),
            video.hevc_main10,
        ),
        (
            4,
            r#"video/mp4; codecs="av01.0.08M.10""#,
            "pq",
            Some("smpteSt2094-40"),
            video.av1_main10,
        ),
        (
            5,
            r#"video/mp4; codecs="vp09.02.41.10""#,
            "pq",
            Some("smpteSt2094-40"),
            video.vp9_profile2,
        ),
        (6, hevc_main10_ct, "hlg", None, video.hevc_main10),
        (
            7,
            r#"video/mp4; codecs="av01.0.08M.10""#,
            "hlg",
            None,
            video.av1_main10,
        ),
        (
            8,
            r#"video/mp4; codecs="vp09.02.41.10""#,
            "hlg",
            None,
            video.vp9_profile2,
        ),
        (9, r#"video/mp4; codecs="dvh1.05.06""#, "pq", None, dvh1_p5),
        (10, r#"video/mp4; codecs="dvh1.08.06""#, "pq", None, dvh1_p8),
        (
            11,
            r#"video/mp4; codecs="dav1.10.08""#,
            "pq",
            None,
            dav1_p10,
        ),
    ];
    video.hevc_hdr = Some(CodecHdrSupport::default());
    video.av1_hdr = Some(CodecHdrSupport::default());
    video.vp9_hdr = Some(CodecHdrSupport::default());

    let mut slots = Vec::new();
    let mut configs = Vec::new();
    for (slot, ct, transfer, meta, enabled) in candidates {
        if enabled {
            slots.push(slot);
            configs.push(make_cfg(ct, transfer, meta));
        }
    }
    if configs.is_empty() {
        return;
    }
    let Ok(payload) = serde_json::to_string(&configs) else {
        return;
    };
    let Ok(raw) = wasm_bindgen_futures::JsFuture::from(super::bridge::decoding_info_supported(
        &payload,
        DECODING_INFO_TIMEOUT_MS,
    ))
    .await
    else {
        return;
    };
    let Some(json) = raw.as_string() else {
        return;
    };
    let Ok(raw_flags) = serde_json::from_str::<Vec<bool>>(&json) else {
        return;
    };
    let mut flags = [false; 12];
    for (slot, supported) in slots.into_iter().zip(raw_flags) {
        flags[usize::from(slot)] = supported;
    }
    let hevc_hdr = CodecHdrSupport {
        hdr10: flags[0],
        hdr10_plus: flags[3],
        hlg: flags[6],
    };
    let av1_hdr = CodecHdrSupport {
        hdr10: flags[1],
        hdr10_plus: flags[4],
        hlg: flags[7],
    };
    let vp9_hdr = CodecHdrSupport {
        hdr10: flags[2],
        hdr10_plus: flags[5],
        hlg: flags[8],
    };
    video.hevc_hdr = Some(hevc_hdr);
    video.av1_hdr = Some(av1_hdr);
    video.vp9_hdr = Some(vp9_hdr);
    video.hdr10 = hevc_hdr.hdr10 || av1_hdr.hdr10 || vp9_hdr.hdr10;
    video.hdr10_plus = hevc_hdr.hdr10_plus || av1_hdr.hdr10_plus || vp9_hdr.hdr10_plus;
    video.hlg = hevc_hdr.hlg || av1_hdr.hlg || vp9_hdr.hlg;
    if flags[9] {
        video.dolby_vision_hevc_profiles.push(5);
    }
    if flags[10] {
        video.dolby_vision_hevc_profiles.push(8);
    }
    video.dolby_vision_av1 = flags[11];
}

#[cfg(target_arch = "wasm32")]
fn load_cached_caps_from_storage(user_agent: &str) -> Option<ClientMediaCapabilities> {
    let raw = web_sys::window()
        .and_then(|w| w.session_storage().ok().flatten())
        .and_then(|s| s.get_item(CAPS_STORAGE_KEY).ok().flatten());
    parse_cached_caps(raw.as_deref(), user_agent)
}

#[cfg(target_arch = "wasm32")]
fn save_cached_caps_to_storage(user_agent: &str, caps: &ClientMediaCapabilities) {
    let Some(json) = format_cached_caps(user_agent, caps) else {
        return;
    };
    if let Some(storage) = web_sys::window().and_then(|w| w.session_storage().ok().flatten()) {
        let _ = storage.set_item(CAPS_STORAGE_KEY, &json);
    }
}

/// Synchronously return cached capabilities from memory or `sessionStorage` if already probed
/// for the current user-agent.
#[cfg(target_arch = "wasm32")]
pub(crate) fn cached_capabilities_sync() -> Option<ClientMediaCapabilities> {
    if let Some(cached) = CACHED_CAPS.with(|slot| slot.borrow().clone()) {
        return Some(cached);
    }
    let user_agent = web_sys::window()?.navigator().user_agent().ok()?;
    let cached = load_cached_caps_from_storage(&user_agent)?;
    CACHED_CAPS.with(|slot| *slot.borrow_mut() = Some(cached.clone()));
    Some(cached)
}

#[cfg(target_arch = "wasm32")]
struct InFlightCapsGuard {
    finished: bool,
}

#[cfg(target_arch = "wasm32")]
impl Drop for InFlightCapsGuard {
    fn drop(&mut self) {
        if !self.finished {
            IN_FLIGHT_CAPS.with(|slot| {
                let _ = slot.borrow_mut().take();
            });
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn probe_capabilities() -> ClientMediaCapabilities {
    if let Some(cached) = cached_capabilities_sync() {
        return cached;
    }

    // Deduplicate concurrent callers (e.g. speculative warm-up in `open_inner` + `begin_negotiation`).
    let waiter = IN_FLIGHT_CAPS.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(waiters) = guard.as_mut() {
            let (tx, rx) = oneshot::channel();
            waiters.push(tx);
            Some(rx)
        } else {
            *guard = Some(Vec::new());
            None
        }
    });
    if let Some(rx) = waiter {
        return rx
            .await
            .ok()
            .or_else(cached_capabilities_sync)
            .unwrap_or_default();
    }

    let mut guard = InFlightCapsGuard { finished: false };
    let caps = probe_capabilities_uncached().await;
    guard.finished = true;

    let waiters = IN_FLIGHT_CAPS
        .with(|slot| slot.borrow_mut().take())
        .unwrap_or_default();
    for tx in waiters {
        let _ = tx.send(caps.clone());
    }
    caps
}

#[cfg(target_arch = "wasm32")]
async fn probe_capabilities_uncached() -> ClientMediaCapabilities {
    let Some(window) = web_sys::window() else {
        return ClientMediaCapabilities::default();
    };
    let Some(document) = window.document() else {
        return ClientMediaCapabilities::default();
    };
    let Ok(el) = document.create_element("video") else {
        return ClientMediaCapabilities::default();
    };
    let Ok(video_el) = wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlVideoElement>(el) else {
        return ClientMediaCapabilities::default();
    };

    let user_agent = window.navigator().user_agent().unwrap_or_default();
    if let Some(cached) = load_cached_caps_from_storage(&user_agent) {
        CACHED_CAPS.with(|slot| *slot.borrow_mut() = Some(cached.clone()));
        return cached;
    }

    let uach_raw = super::bridge::get_ua_ch_info_json();
    let uach = serde_json::from_str::<UaChInfo>(&uach_raw).unwrap_or_default();
    let max_touch_points = super::bridge::max_touch_points().max(0.0) as u32;

    let has_media_source = super::bridge::has_media_source();
    let has_managed_media_source = super::bridge::has_managed_media_source();
    let mse = has_media_source || has_managed_media_source;

    let mut memo = CanPlayMemo::new(&video_el);

    // Probe H.264 highest-to-lowest once (includes High 4.0, Main 3.0, Baseline 3.0).
    let h264_max_level = highest_supported_level(
        &[
            (r#"video/mp4; codecs="avc1.64003e""#, 62),
            (r#"video/mp4; codecs="avc1.640034""#, 52),
            (r#"video/mp4; codecs="avc1.640033""#, 51),
            (r#"video/mp4; codecs="avc1.64002a""#, 42),
            (r#"video/mp4; codecs="avc1.640029""#, 41),
            (r#"video/mp4; codecs="avc1.640028""#, 40),
            (r#"video/mp4; codecs="avc1.4D401F""#, 31),
            (r#"video/mp4; codecs="avc1.4D401E""#, 30),
            (r#"video/mp4; codecs="avc1.42E01E""#, 30),
        ],
        |m| memo.can_play(m),
    );
    let h264 = h264_max_level > 0;
    let h264_high10 = memo.can_play(r#"video/mp4; codecs="avc1.6E0028""#)
        || memo.can_play(r#"video/mp4; codecs="avc1.6E0033""#);

    let hevc = memo.can_play(r#"video/mp4; codecs="hvc1.1.6.L120.90""#)
        || memo.can_play(r#"video/mp4; codecs="hev1.1.6.L120.90""#);
    let hevc_main10_hvc1 = memo.can_play(r#"video/mp4; codecs="hvc1.2.4.L120.B0""#);
    let hevc_main10 = hevc_main10_hvc1 || memo.can_play(r#"video/mp4; codecs="hev1.2.4.L120.B0""#);
    let hevc_max_level = if hevc {
        highest_supported_level(
            &[
                (r#"video/mp4; codecs="hvc1.1.6.L186.90""#, 186),
                (r#"video/mp4; codecs="hev1.1.6.L186.90""#, 186),
                (r#"video/mp4; codecs="hvc1.1.6.L183.90""#, 183),
                (r#"video/mp4; codecs="hev1.1.6.L183.90""#, 183),
                (r#"video/mp4; codecs="hvc1.1.6.L153.90""#, 153),
                (r#"video/mp4; codecs="hev1.1.6.L153.90""#, 153),
                (r#"video/mp4; codecs="hvc1.1.6.L150.90""#, 150),
                (r#"video/mp4; codecs="hev1.1.6.L150.90""#, 150),
                (r#"video/mp4; codecs="hvc1.1.6.L123.90""#, 123),
                (r#"video/mp4; codecs="hev1.1.6.L123.90""#, 123),
            ],
            |m| memo.can_play(m),
        )
        .max(120)
    } else {
        0
    };

    let av1 = memo.can_play(r#"video/mp4; codecs="av01.0.08M.08""#);
    let av1_main10 = memo.can_play(r#"video/mp4; codecs="av01.0.08M.10""#);
    let av1_max_level = if av1 {
        highest_supported_level(
            &[
                (r#"video/mp4; codecs="av01.0.19M.08""#, 19),
                (r#"video/mp4; codecs="av01.0.15M.08""#, 15),
                (r#"video/mp4; codecs="av01.0.13M.08""#, 13),
                (r#"video/mp4; codecs="av01.0.12M.08""#, 12),
            ],
            |m| memo.can_play(m),
        )
        .max(8)
    } else {
        0
    };

    let mut video = VideoCodecSupport {
        h264,
        h264_high10,
        h264_max_level,
        hevc,
        hevc_main10,
        hevc_max_level,
        av1,
        av1_main10,
        av1_max_level,
        vp8: memo.can_play(r#"video/webm; codecs="vp8""#),
        vp9: memo.can_play(r#"video/webm; codecs="vp9""#)
            || memo.can_play(r#"video/mp4; codecs="vp09.00.41.08""#),
        vp9_profile2: memo.can_play(r#"video/webm; codecs="vp09.02.41.10""#)
            || memo.can_play(r#"video/mp4; codecs="vp09.02.41.10""#),
        mpeg2: false,
        vc1: false,
        hdr10: false,
        hdr10_plus: false,
        hlg: false,
        hevc_hdr: None,
        av1_hdr: None,
        vp9_hdr: None,
        dolby_vision_hevc_profiles: Vec::new(),
        dolby_vision_av1: false,
        anamorphic: true,
    };
    probe_hdr_and_dv(&mut memo, hevc_main10_hvc1, &mut video).await;

    let audio = AudioCodecSupport {
        aac: memo.can_play(r#"audio/mp4; codecs="mp4a.40.2""#),
        aac_he: memo.can_play(r#"audio/mp4; codecs="mp4a.40.5""#),
        mp3: memo.can_play("audio/mpeg"),
        mp3_in_mp4: memo.can_play(r#"audio/mp4; codecs="mp4a.69""#)
            || memo.can_play(r#"audio/mp4; codecs="mp4a.6B""#)
            || memo.can_play(r#"audio/mp4; codecs="mp3""#),
        ac3: memo.can_play_probably(r#"audio/mp4; codecs="ac-3""#),
        eac3: memo.can_play_probably(r#"audio/mp4; codecs="ec-3""#),
        dts: memo.can_play_probably(r#"audio/mp4; codecs="dtsc""#)
            || memo.can_play_probably(r#"audio/mp4; codecs="dtse""#)
            || memo.can_play_probably(r#"audio/mp4; codecs="dtsh""#)
            || memo.can_play_probably(r#"audio/mp4; codecs="dtsl""#)
            || memo.can_play_probably(r#"audio/mp4; codecs="dtsx""#),
        truehd: memo.can_play_probably(r#"audio/mp4; codecs="mlpa""#),
        flac: memo.can_play("audio/flac"),
        flac_in_mp4: memo.can_play(r#"audio/mp4; codecs="fLaC""#)
            || memo.can_play(r#"audio/mp4; codecs="flac""#),
        alac: memo.can_play_probably(r#"audio/mp4; codecs="alac""#),
        opus: memo.can_play(r#"audio/webm; codecs="opus""#)
            || memo.can_play(r#"audio/ogg; codecs="opus""#),
        opus_in_mp4: memo.can_play(r#"audio/mp4; codecs="Opus""#)
            || memo.can_play(r#"audio/mp4; codecs="opus""#),
        vorbis: memo.can_play(r#"audio/webm; codecs="vorbis""#)
            || memo.can_play(r#"audio/ogg; codecs="vorbis""#),
        pcm: memo.can_play(r#"audio/wav; codecs="1""#),
    };

    let ua_lower = user_agent.to_ascii_lowercase();
    let is_ios = ua_lower.contains("iphone")
        || ua_lower.contains("ipad")
        || ua_lower.contains("ipod")
        || (ua_lower.contains("macintosh") && max_touch_points > 1);
    let use_mse_hls = mse && !is_ios;
    let mut hls_check = |mime: &'static str| {
        if use_mse_hls {
            super::bridge::mse_is_type_supported(mime)
        } else {
            memo.can_play(mime)
        }
    };

    let hls_h264 = hls_check(r#"video/mp4; codecs="avc1.640028""#)
        || hls_check(r#"video/mp4; codecs="avc1.4D401E""#)
        || hls_check(r#"video/mp4; codecs="avc1.42E01E""#);
    let hls_hevc = hls_check(r#"video/mp4; codecs="hvc1.1.6.L120.90""#);
    let hls_av1 = hls_check(r#"video/mp4; codecs="av01.0.08M.08""#);
    let hls_aac = hls_check(r#"audio/mp4; codecs="mp4a.40.2""#);
    let hls_mp3 = hls_check(r#"audio/mp4; codecs="mp4a.69""#)
        || hls_check(r#"audio/mp4; codecs="mp4a.6B""#)
        || hls_check(r#"audio/mp4; codecs="mp3""#);
    let hls_ac3 = audio.ac3 && hls_check(r#"audio/mp4; codecs="ac-3""#);
    let hls_eac3 = audio.eac3 && hls_check(r#"audio/mp4; codecs="ec-3""#);
    let hls_opus =
        hls_check(r#"audio/mp4; codecs="Opus""#) || hls_check(r#"audio/mp4; codecs="opus""#);
    let hls_flac =
        hls_check(r#"audio/mp4; codecs="fLaC""#) || hls_check(r#"audio/mp4; codecs="flac""#);

    let can_play_native_hls =
        memo.can_play("application/vnd.apple.mpegurl") || memo.can_play("application/x-mpegURL");
    let can_play_mp4 = memo.can_play("video/mp4");
    let can_play_webm = memo.can_play("video/webm");
    let can_play_mkv = memo.can_play("video/x-matroska");
    let can_play_mov = memo.can_play("video/quicktime");

    let input = BrowserProbeInput {
        user_agent: user_agent.clone(),
        ua_brands: uach.brands,
        ua_mobile: uach.mobile,
        max_touch_points,
        has_media_source,
        has_managed_media_source,
        has_audio_tracks: super::bridge::has_audio_tracks(&video_el),
        has_wasm: super::bridge::has_web_assembly(),
        has_offscreen_canvas: super::bridge::has_offscreen_canvas(),
        can_play_native_hls,
        can_play_mp4,
        can_play_webm,
        can_play_mkv,
        can_play_mov,
        hls_mse_fmp4: mse
            && super::bridge::mse_is_type_supported(r#"video/mp4; codecs="avc1.42E01E,mp4a.40.2""#),
        hls_h264,
        hls_hevc,
        hls_av1,
        hls_aac,
        hls_mp3,
        hls_ac3,
        hls_eac3,
        hls_opus,
        hls_flac,
        video,
        audio,
    };

    let caps = build_capabilities(&input);
    CACHED_CAPS.with(|slot| *slot.borrow_mut() = Some(caps.clone()));
    save_cached_caps_to_storage(&user_agent, &caps);
    caps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_chrome_disables_native_hls_and_keeps_mkv() {
        let input = BrowserProbeInput {
            user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36".into(),
            ua_brands: vec!["Chromium".into(), "Google Chrome".into()],
            has_media_source: true,
            can_play_native_hls: true, // desktop Chrome reports "maybe"
            can_play_mp4: true,
            can_play_mkv: true,
            has_wasm: true,
            has_offscreen_canvas: true,
            hls_mse_fmp4: true,
            hls_h264: true,
            hls_aac: true,
            ..BrowserProbeInput::default()
        };
        let caps = build_capabilities(&input);
        assert_eq!(caps.browser, ClientBrowserFamily::Chromium);
        assert!(!caps.native_hls);
        assert!(!caps.native_hls_fmp4);
        assert!(caps.containers.mkv);
        assert!(caps.hls.mse_fmp4);
        assert!(caps.hls.mse_ts);
        assert!(!caps.secondary_audio);
        assert_eq!(caps.max_audio_channels, 6);
        assert!(caps.subtitles.ass);
        assert!(caps.subtitles.pgs);
    }

    #[test]
    fn safari_enables_native_hls_disables_mkv_and_keeps_secondary_audio() {
        let input = BrowserProbeInput {
            user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15".into(),
            has_media_source: true,
            has_audio_tracks: true,
            can_play_native_hls: true,
            can_play_mp4: true,
            can_play_mkv: true,
            ..BrowserProbeInput::default()
        };
        let caps = build_capabilities(&input);
        assert_eq!(caps.browser, ClientBrowserFamily::Safari);
        assert!(caps.native_hls);
        assert!(caps.native_hls_fmp4);
        assert!(!caps.containers.mkv);
        assert!(caps.secondary_audio);
    }

    #[test]
    fn ios_mobile_without_ac3_caps_audio_channels_to_two() {
        let input = BrowserProbeInput {
            user_agent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/130.0.0.0 Mobile/15E148 Safari/604.1".into(),
            has_managed_media_source: true,
            can_play_native_hls: true,
            can_play_mp4: true,
            ..BrowserProbeInput::default()
        };
        let caps = build_capabilities(&input);
        assert_eq!(caps.browser, ClientBrowserFamily::Safari);
        assert!(caps.is_ios);
        assert!(caps.is_mobile);
        assert!(caps.mse);
        assert!(caps.managed_mse);
        assert!(caps.native_hls);
        assert_eq!(caps.max_audio_channels, 2);
    }

    #[test]
    fn firefox_disables_mkv_and_native_hls() {
        let input = BrowserProbeInput {
            user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:136.0) Gecko/20100101 Firefox/136.0"
                .into(),
            has_media_source: true,
            can_play_mp4: true,
            can_play_mkv: true,
            can_play_native_hls: true,
            ..BrowserProbeInput::default()
        };
        let caps = build_capabilities(&input);
        assert_eq!(caps.browser, ClientBrowserFamily::Firefox);
        assert!(!caps.containers.mkv);
        assert!(!caps.native_hls);
    }

    #[test]
    fn session_storage_caps_cache_round_trips_and_checks_user_agent() {
        let caps = ClientMediaCapabilities {
            browser: ClientBrowserFamily::Chromium,
            mse: true,
            max_audio_channels: 6,
            ..ClientMediaCapabilities::default()
        };
        let ua = "Mozilla/5.0 Chrome/159.0";
        let raw = format_cached_caps(ua, &caps).unwrap();
        assert_eq!(parse_cached_caps(Some(&raw), ua), Some(caps));
        assert_eq!(
            parse_cached_caps(Some(&raw), "Mozilla/5.0 Firefox/136.0"),
            None
        );
        assert_eq!(parse_cached_caps(Some("{bad"), ua), None);
        assert_eq!(parse_cached_caps(None, ua), None);
        assert_eq!(
            format_cached_caps("", &ClientMediaCapabilities::default()),
            None
        );
    }
}
