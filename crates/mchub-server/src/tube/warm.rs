//! Fetches the start of a video before the player asks for it.

use super::ranges::MediaFile;
use super::relay::{StartPicks, VideoPick, WarmFile};
use crate::state::AppState;
use mchub_models::{TubeCodecPref, TubePrefs, TubeQualityPref};
use mchub_youtube::formats::{is_english_lang, CodecFamily, FormatSelection};
use mchub_youtube::{ExtractedWatch, MediaFormat};
use std::sync::Arc;

/// Height a player starts with before anybody here has shown what theirs does.
const USUAL_HEIGHT: u32 = 720;
/// AAC 128 kbps, what players take first.
const USUAL_AUDIO_ITAG: u32 = 140;

/// Starts fetching what a player opening `watch` asks for first (init and index ranges, the
/// segments at `start_secs`), so those requests are answered from memory. Returns at once and
/// never fails: without it playback is only slower.
pub fn warm_start(
    state: &Arc<AppState>,
    watch: &ExtractedWatch,
    prefs: &TubePrefs,
    start_secs: f64,
) {
    if is_broadcast(watch) {
        if !super::live::warm(state, watch) {
            super::hls::warm(state, watch);
        }
        return;
    }
    let relay = &state.tube.relay;
    let file =
        |format: &MediaFormat| MediaFile::of(watch.video_id(), &watch.client_profile.key, format);
    let files = first_formats(&watch.selection, prefs, &relay.start_picks())
        .into_iter()
        .filter_map(|(format, segment)| {
            Some(WarmFile {
                file: file(format)?,
                segment,
            })
        })
        .collect();
    relay.warm_start(files, start_secs);
}

fn is_broadcast(watch: &ExtractedWatch) -> bool {
    watch.player.live.is_some() && !watch.selection.supports_dash()
}

/// [`warm_start`] for a video that nobody opened yet. A broadcast is only looked at: most guesses
/// are wrong, and its segments would be old in a moment. Returns when that is done.
pub async fn warm_guess(
    state: &Arc<AppState>,
    watch: &ExtractedWatch,
    prefs: &TubePrefs,
    start_secs: f64,
) {
    if !is_broadcast(watch) {
        warm_start(state, watch, prefs, start_secs);
    } else if !super::live::glance(state, watch).await {
        if let Some(warming) = super::hls::warm(state, watch) {
            let _ = warming.await;
        }
    }
}

/// The formats a player is likely to open first; `true` where the first segment is worth
/// fetching too. Indexes are about 2 KB, so the next best guesses get theirs as well.
fn first_formats<'a>(
    selection: &'a FormatSelection,
    prefs: &TubePrefs,
    picks: &StartPicks,
) -> Vec<(&'a MediaFormat, bool)> {
    let mut chosen: Vec<(&MediaFormat, bool)> = Vec::new();
    for formats in [
        first_videos(&selection.video, prefs, &picks.video),
        first_audios(&selection.audio, prefs, &picks.audio_itags),
    ] {
        for (n, format) in formats.into_iter().enumerate() {
            if !chosen.iter().any(|(known, _)| *known == format) {
                chosen.push((format, n == 0));
            }
        }
    }
    chosen
}

fn first_videos<'a>(
    formats: &'a [MediaFormat],
    prefs: &TubePrefs,
    picks: &[VideoPick],
) -> Vec<&'a MediaFormat> {
    let cap = match prefs.quality {
        TubeQualityPref::MaxHeight(height) if height > 0 => u32::from(height),
        _ => u32::MAX,
    };
    let usual = |family| VideoPick {
        family,
        height: USUAL_HEIGHT,
        hdr: false,
    };
    let preferred = match prefs.codec {
        TubeCodecPref::H264 => Some(CodecFamily::Avc1),
        TubeCodecPref::Vp9 => Some(CodecFamily::Vp9),
        TubeCodecPref::Av1 => Some(CodecFamily::Av1),
        TubeCodecPref::Auto | TubeCodecPref::Unknown => None,
    };
    let offered = |p: &VideoPick| formats.iter().any(|f| f.codec_family == p.family);
    let mut picks: Vec<VideoPick> = picks.iter().copied().filter(offered).collect();
    if let Some(wanted) = preferred.map(usual).filter(offered) {
        picks.retain(|p| p.family == wanted.family);
        picks.push(wanted);
        picks.truncate(1);
    } else if picks.is_empty() {
        picks = vec![usual(CodecFamily::Avc1), usual(CodecFamily::Vp9)];
    }
    picks.truncate(2);
    let mut chosen = Vec::new();
    for (n, pick) in picks.iter().enumerate() {
        let height = |f: &MediaFormat| f.quality_height().unwrap_or(0);
        // Tallest first, as in `FormatSelection::video`.
        let mut rungs: Vec<&MediaFormat> = formats
            .iter()
            .filter(|f| f.codec_family == pick.family && height(f) <= cap)
            .collect();
        if rungs.iter().any(|f| f.is_hdr == pick.hdr) {
            rungs.retain(|f| f.is_hdr == pick.hdr);
        }
        let Some(at) = rungs
            .iter()
            .position(|f| height(f) <= pick.height)
            .or(rungs.len().checked_sub(1))
        else {
            continue;
        };
        chosen.push(rungs[at]);
        if n == 0 {
            // The player goes one up as soon as it has seen how fast the line is.
            chosen.extend(at.checked_sub(1).map(|above| rungs[above]));
        }
    }
    chosen
}

fn first_audios<'a>(
    formats: &'a [MediaFormat],
    prefs: &TubePrefs,
    itags: &[u32],
) -> Vec<&'a MediaFormat> {
    // The web app takes the preferred language, else English, else the main track.
    let track = [prefs.audio_lang.as_deref(), Some("en")]
        .into_iter()
        .flatten()
        .find_map(|lang| {
            formats
                .iter()
                .filter(|f| !f.is_drc && same_language(&f.language(), lang))
                .min_by_key(|f| (f.is_descriptive_audio(), !f.is_original_audio()))
        })
        .or(formats.first());
    let Some(track) = track else {
        return Vec::new();
    };
    let key = track.audio_track_key();
    let of_track: Vec<&MediaFormat> = formats
        .iter()
        .filter(|f| f.audio_track_key() == key && f.is_drc == track.is_drc)
        .collect();
    let itags = match itags {
        [] => &[USUAL_AUDIO_ITAG],
        known => &known[..known.len().min(2)],
    };
    let chosen: Vec<&MediaFormat> = itags
        .iter()
        .filter_map(|itag| of_track.iter().find(|f| f.itag == *itag).copied())
        .collect();
    if chosen.is_empty() {
        return vec![track];
    }
    chosen
}

fn same_language(a: &str, b: &str) -> bool {
    let primary = |lang: &str| {
        lang.split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    primary(a) == primary(b) || (is_english_lang(a) && is_english_lang(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_youtube::select_formats;

    fn video(itag: u32, family: &str, height: u32, fps: u32) -> serde_json::Value {
        serde_json::json!({
            "itag": itag, "url": "", "mime_type": "video/mp4", "codecs": "",
            "codec_family": family, "kind": "video_only", "bitrate": height * fps,
            "width": height * 16 / 9, "height": height, "fps": fps,
            "is_hdr": (330..=337).contains(&itag),
        })
    }

    fn audio(itag: u32, lang: &str, original: bool, drc: bool) -> serde_json::Value {
        serde_json::json!({
            "itag": itag, "url": "", "mime_type": "audio/mp4", "codecs": "",
            "codec_family": if itag < 200 { "aac" } else { "opus" }, "kind": "audio_only",
            "bitrate": itag, "is_drc": drc, "xtags": format!("{lang}{drc}"),
            "audio_track": {
                "id": format!("{lang}.1"), "display_name": lang, "lang": lang,
                "is_default": original, "is_original": original,
            },
        })
    }

    /// What `select_formats` makes of a video with a Spanish original and an English dub.
    fn selection() -> FormatSelection {
        let mut formats = vec![
            video(134, "avc1", 360, 30),
            video(136, "avc1", 720, 30),
            video(298, "avc1", 720, 60),
            video(299, "avc1", 1080, 60),
            video(244, "vp9", 480, 30),
            video(302, "vp9", 720, 60),
            video(303, "vp9", 1080, 60),
            video(334, "vp9", 720, 60),
            video(335, "vp9", 1080, 60),
        ];
        for (lang, original) in [("es", true), ("en-US", false)] {
            for drc in [false, true] {
                formats.push(audio(139, lang, original, drc));
                formats.push(audio(140, lang, original, drc));
                formats.push(audio(251, lang, original, drc));
            }
        }
        let formats: Vec<MediaFormat> = formats
            .into_iter()
            .map(|mut f| {
                f["content_length"] = 1_000_000.into();
                f["init_range"] = serde_json::json!({ "start": 0, "end": 99 });
                f["index_range"] = serde_json::json!({ "start": 100, "end": 199 });
                serde_json::from_value(f).expect("format")
            })
            .collect();
        select_formats(&formats, 0)
    }

    fn picked(prefs: &TubePrefs, picks: &StartPicks) -> Vec<(u32, String, bool)> {
        first_formats(&selection(), prefs, picks)
            .into_iter()
            .map(|(f, segment)| {
                let lang = if f.is_video() {
                    String::new()
                } else {
                    f.language()
                };
                assert!(!f.is_drc);
                (f.itag, lang, segment)
            })
            .collect()
    }

    fn itags(prefs: &TubePrefs, picks: &StartPicks) -> Vec<u32> {
        picked(prefs, picks).into_iter().map(|p| p.0).collect()
    }

    fn pick(family: CodecFamily, height: u32, hdr: bool) -> VideoPick {
        VideoPick {
            family,
            height,
            hdr,
        }
    }

    #[test]
    fn without_experience_the_usual_formats_are_fetched() {
        let en = "en-US".to_string();
        assert_eq!(
            picked(&TubePrefs::default(), &StartPicks::default()),
            [
                (298, String::new(), true),
                (299, String::new(), false),
                (302, String::new(), false),
                (140, en, true),
            ]
        );
    }

    #[test]
    fn what_players_opened_before_comes_first() {
        let picks = StartPicks {
            video: vec![
                pick(CodecFamily::Vp9, 480, false),
                pick(CodecFamily::Avc1, 720, false),
                pick(CodecFamily::Avc1, 1080, false),
            ],
            audio_itags: vec![251, 139, 140],
        };
        let prefs = TubePrefs::default();
        assert_eq!(itags(&prefs, &picks), [244, 302, 298, 251, 139]);
        let picks = StartPicks {
            video: vec![
                pick(CodecFamily::Vp9, 1080, true),
                pick(CodecFamily::Av1, 720, false),
            ],
            audio_itags: vec![999],
        };
        assert_eq!(
            itags(&prefs, &picks)[..1],
            [335],
            "HDR only for who takes it"
        );
        assert_eq!(
            itags(&prefs, &picks).len(),
            2,
            "no AV1 here, audio all the same"
        );
        let picks = StartPicks {
            video: vec![pick(CodecFamily::Av1, 1080, false)],
            audio_itags: vec![140],
        };
        assert_eq!(
            itags(&prefs, &picks),
            [298, 299, 302, 140],
            "back to the usual"
        );
    }

    #[test]
    fn preferences_decide_over_habits() {
        let picks = StartPicks {
            video: vec![pick(CodecFamily::Avc1, 1080, false)],
            audio_itags: vec![140],
        };
        let mut prefs = TubePrefs {
            codec: TubeCodecPref::Vp9,
            quality: TubeQualityPref::MaxHeight(500),
            audio_lang: Some("es-MX".into()),
            ..TubePrefs::default()
        };
        let es = "es".to_string();
        let expected = [(244, String::new(), true), (140, es, true)];
        assert_eq!(picked(&prefs, &picks), expected);
        // Lower than anything there is: the lowest. A codec the video does not have: any.
        prefs.quality = TubeQualityPref::MaxHeight(720);
        prefs.codec = TubeCodecPref::Av1;
        assert_eq!(itags(&prefs, &picks), [298, 140]);
        prefs.audio_lang = Some("ja".into());
        assert_eq!(picked(&prefs, &picks)[1].1, "en-US");
    }

    #[test]
    fn a_video_without_formats_needs_nothing() {
        let none = FormatSelection::default();
        assert!(first_formats(&none, &TubePrefs::default(), &StartPicks::default()).is_empty());
    }

    #[test]
    fn premium_1080p_is_warmed_ahead_of_standard_at_the_same_height() {
        let mut formats = vec![
            video(247, "vp9", 720, 30),
            video(248, "vp9", 1080, 30),
            video(356, "vp9", 1080, 30),
            audio(140, "en-US", true, false),
        ];
        formats[2]["quality_label"] = "1080p Premium".into();
        formats[2]["is_premium"] = true.into();
        formats[2]["bitrate"] = 4_500_000.into();
        let formats: Vec<MediaFormat> = formats
            .into_iter()
            .map(|mut f| {
                f["content_length"] = 1_000_000.into();
                f["init_range"] = serde_json::json!({ "start": 0, "end": 99 });
                f["index_range"] = serde_json::json!({ "start": 100, "end": 199 });
                serde_json::from_value(f).expect("format")
            })
            .collect();
        let sel = select_formats(&formats, 0);
        let picks = StartPicks {
            video: vec![pick(CodecFamily::Vp9, 1080, false)],
            audio_itags: vec![140],
        };
        assert_eq!(
            first_formats(&sel, &TubePrefs::default(), &picks)
                .into_iter()
                .map(|(f, _)| f.itag)
                .collect::<Vec<_>>(),
            vec![356, 140]
        );
    }
}
