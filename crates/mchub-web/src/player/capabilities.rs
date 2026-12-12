//! Browser media capability probe (§7.1). Cached once per page load.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;

#[cfg(target_arch = "wasm32")]
use mchub_models::CodecHdrSupport;
use mchub_models::{
    AudioCodecSupport, ClientBrowserFamily, ClientMediaCapabilities, ContainerSupport, HlsSupport,
    SubtitleRendererSupport, VideoCodecSupport,
};

#[cfg(target_arch = "wasm32")]
const DECODING_INFO_TIMEOUT_MS: u32 = 300;

#[cfg(target_arch = "wasm32")]
thread_local! {
    static CACHED_CAPS: RefCell<Option<ClientMediaCapabilities>> = const { RefCell::new(None) };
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
fn can_play(video: &web_sys::HtmlVideoElement, mime: &str) -> bool {
    !video.can_play_type(mime).is_empty()
}

#[cfg(target_arch = "wasm32")]
fn can_play_probably(video: &web_sys::HtmlVideoElement, mime: &str) -> bool {
    video.can_play_type(mime) == "probably"
}

#[cfg(target_arch = "wasm32")]
fn highest_supported_level<F: Fn(&str) -> bool>(probes: &[(&str, u16)], check: F) -> u16 {
    for &(mime, level) in probes {
        if check(mime) {
            return level;
        }
    }
    0
}

#[cfg(target_arch = "wasm32")]
async fn probe_hdr_and_dv(video_el: &web_sys::HtmlVideoElement, video: &mut VideoCodecSupport) {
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

    let hevc_main10_ct = if can_play(video_el, r#"video/mp4; codecs="hvc1.2.4.L120.B0""#) {
        r#"video/mp4; codecs="hvc1.2.4.L120.B0""#
    } else {
        r#"video/mp4; codecs="hev1.2.4.L120.B0""#
    };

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
        (
            9,
            r#"video/mp4; codecs="dvh1.05.06""#,
            "pq",
            None,
            video.hevc && can_play(video_el, r#"video/mp4; codecs="dvh1.05.06""#),
        ),
        (
            10,
            r#"video/mp4; codecs="dvh1.08.06""#,
            "pq",
            None,
            video.hevc && can_play(video_el, r#"video/mp4; codecs="dvh1.08.06""#),
        ),
        (
            11,
            r#"video/mp4; codecs="dav1.10.08""#,
            "pq",
            None,
            video.av1 && can_play(video_el, r#"video/mp4; codecs="dav1.10.08""#),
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
pub(crate) async fn probe_capabilities() -> ClientMediaCapabilities {
    if let Some(cached) = CACHED_CAPS.with(|slot| slot.borrow().clone()) {
        return cached;
    }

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
    let uach_raw = super::bridge::get_ua_ch_info_json();
    let uach = serde_json::from_str::<UaChInfo>(&uach_raw).unwrap_or_default();
    let max_touch_points = super::bridge::max_touch_points().max(0.0) as u32;

    let has_media_source = super::bridge::has_media_source();
    let has_managed_media_source = super::bridge::has_managed_media_source();
    let mse = has_media_source || has_managed_media_source;

    let h264 = can_play(&video_el, r#"video/mp4; codecs="avc1.42E01E""#)
        || can_play(&video_el, r#"video/mp4; codecs="avc1.4D401E""#)
        || can_play(&video_el, r#"video/mp4; codecs="avc1.640028""#);
    let h264_high10 = can_play(&video_el, r#"video/mp4; codecs="avc1.6E0028""#)
        || can_play(&video_el, r#"video/mp4; codecs="avc1.6E0033""#);
    let mut h264_max_level = highest_supported_level(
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
        |m| can_play(&video_el, m),
    );
    if h264 && h264_max_level == 0 {
        h264_max_level = 30;
    }

    let hevc = can_play(&video_el, r#"video/mp4; codecs="hvc1.1.6.L120.90""#)
        || can_play(&video_el, r#"video/mp4; codecs="hev1.1.6.L120.90""#);
    let hevc_main10 = can_play(&video_el, r#"video/mp4; codecs="hvc1.2.4.L120.B0""#)
        || can_play(&video_el, r#"video/mp4; codecs="hev1.2.4.L120.B0""#);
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
                (r#"video/mp4; codecs="hvc1.1.6.L120.90""#, 120),
                (r#"video/mp4; codecs="hev1.1.6.L120.90""#, 120),
            ],
            |m| can_play(&video_el, m),
        )
        .max(120)
    } else {
        0
    };

    let av1 = can_play(&video_el, r#"video/mp4; codecs="av01.0.08M.08""#);
    let av1_main10 = can_play(&video_el, r#"video/mp4; codecs="av01.0.08M.10""#);
    let av1_max_level = if av1 {
        highest_supported_level(
            &[
                (r#"video/mp4; codecs="av01.0.19M.08""#, 19),
                (r#"video/mp4; codecs="av01.0.15M.08""#, 15),
                (r#"video/mp4; codecs="av01.0.13M.08""#, 13),
                (r#"video/mp4; codecs="av01.0.12M.08""#, 12),
                (r#"video/mp4; codecs="av01.0.08M.08""#, 8),
            ],
            |m| can_play(&video_el, m),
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
        vp8: can_play(&video_el, r#"video/webm; codecs="vp8""#),
        vp9: can_play(&video_el, r#"video/webm; codecs="vp9""#)
            || can_play(&video_el, r#"video/mp4; codecs="vp09.00.41.08""#),
        vp9_profile2: can_play(&video_el, r#"video/webm; codecs="vp09.02.41.10""#)
            || can_play(&video_el, r#"video/mp4; codecs="vp09.02.41.10""#),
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
    probe_hdr_and_dv(&video_el, &mut video).await;

    let audio = AudioCodecSupport {
        aac: can_play(&video_el, r#"audio/mp4; codecs="mp4a.40.2""#),
        aac_he: can_play(&video_el, r#"audio/mp4; codecs="mp4a.40.5""#),
        mp3: can_play(&video_el, "audio/mpeg"),
        mp3_in_mp4: can_play(&video_el, r#"audio/mp4; codecs="mp4a.69""#)
            || can_play(&video_el, r#"audio/mp4; codecs="mp4a.6B""#)
            || can_play(&video_el, r#"audio/mp4; codecs="mp3""#),
        ac3: can_play_probably(&video_el, r#"audio/mp4; codecs="ac-3""#),
        eac3: can_play_probably(&video_el, r#"audio/mp4; codecs="ec-3""#),
        dts: can_play_probably(&video_el, r#"audio/mp4; codecs="dtsc""#)
            || can_play_probably(&video_el, r#"audio/mp4; codecs="dtse""#)
            || can_play_probably(&video_el, r#"audio/mp4; codecs="dtsh""#)
            || can_play_probably(&video_el, r#"audio/mp4; codecs="dtsl""#)
            || can_play_probably(&video_el, r#"audio/mp4; codecs="dtsx""#),
        truehd: can_play_probably(&video_el, r#"audio/mp4; codecs="mlpa""#),
        flac: can_play(&video_el, "audio/flac"),
        flac_in_mp4: can_play(&video_el, r#"audio/mp4; codecs="fLaC""#)
            || can_play(&video_el, r#"audio/mp4; codecs="flac""#),
        alac: can_play_probably(&video_el, r#"audio/mp4; codecs="alac""#),
        opus: can_play(&video_el, r#"audio/webm; codecs="opus""#)
            || can_play(&video_el, r#"audio/ogg; codecs="opus""#),
        opus_in_mp4: can_play(&video_el, r#"audio/mp4; codecs="Opus""#)
            || can_play(&video_el, r#"audio/mp4; codecs="opus""#),
        vorbis: can_play(&video_el, r#"audio/webm; codecs="vorbis""#)
            || can_play(&video_el, r#"audio/ogg; codecs="vorbis""#),
        pcm: can_play(&video_el, r#"audio/wav; codecs="1""#),
    };

    let ua_lower = user_agent.to_ascii_lowercase();
    let is_ios = ua_lower.contains("iphone")
        || ua_lower.contains("ipad")
        || ua_lower.contains("ipod")
        || (ua_lower.contains("macintosh") && max_touch_points > 1);
    let hls_check = |mime: &str| {
        if mse && !is_ios {
            super::bridge::mse_is_type_supported(mime)
        } else {
            can_play(&video_el, mime)
        }
    };

    let input = BrowserProbeInput {
        user_agent,
        ua_brands: uach.brands,
        ua_mobile: uach.mobile,
        max_touch_points,
        has_media_source,
        has_managed_media_source,
        has_audio_tracks: super::bridge::has_audio_tracks(&video_el),
        has_wasm: super::bridge::has_web_assembly(),
        has_offscreen_canvas: super::bridge::has_offscreen_canvas(),
        can_play_native_hls: can_play(&video_el, "application/vnd.apple.mpegurl")
            || can_play(&video_el, "application/x-mpegURL"),
        can_play_mp4: can_play(&video_el, "video/mp4"),
        can_play_webm: can_play(&video_el, "video/webm"),
        can_play_mkv: can_play(&video_el, "video/x-matroska"),
        can_play_mov: can_play(&video_el, "video/quicktime"),
        hls_mse_fmp4: mse
            && super::bridge::mse_is_type_supported(r#"video/mp4; codecs="avc1.42E01E,mp4a.40.2""#),
        hls_h264: hls_check(r#"video/mp4; codecs="avc1.640028""#)
            || hls_check(r#"video/mp4; codecs="avc1.4D401E""#)
            || hls_check(r#"video/mp4; codecs="avc1.42E01E""#),
        hls_hevc: hls_check(r#"video/mp4; codecs="hvc1.1.6.L120.90""#),
        hls_av1: hls_check(r#"video/mp4; codecs="av01.0.08M.08""#),
        hls_aac: hls_check(r#"audio/mp4; codecs="mp4a.40.2""#),
        hls_mp3: hls_check(r#"audio/mp4; codecs="mp4a.69""#)
            || hls_check(r#"audio/mp4; codecs="mp4a.6B""#)
            || hls_check(r#"audio/mp4; codecs="mp3""#),
        hls_ac3: audio.ac3 && hls_check(r#"audio/mp4; codecs="ac-3""#),
        hls_eac3: audio.eac3 && hls_check(r#"audio/mp4; codecs="ec-3""#),
        hls_opus: hls_check(r#"audio/mp4; codecs="Opus""#)
            || hls_check(r#"audio/mp4; codecs="opus""#),
        hls_flac: hls_check(r#"audio/mp4; codecs="fLaC""#)
            || hls_check(r#"audio/mp4; codecs="flac""#),
        video,
        audio,
    };

    let caps = build_capabilities(&input);
    CACHED_CAPS.with(|slot| *slot.borrow_mut() = Some(caps.clone()));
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
}
