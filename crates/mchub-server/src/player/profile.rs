//! Clean-room Jellyfin 12.4 `DeviceProfile` serializer driven by [`ClientMediaCapabilities`]
//! according to `docs/NATIVE_PLAYER.md` §6 and the Jellyfin 12.4 OpenAPI contract.
//! Intentionally omits `ResponseProfiles` (removed in Jellyfin 12.x).

use mchub_models::{ClientMediaCapabilities, CodecHdrSupport, VideoCodecSupport};
use serde::Serialize;
use std::borrow::Cow;

pub const DEFAULT_MAX_STREAMING_BITRATE: u64 = 120_000_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeviceProfile {
    pub name: &'static str,
    pub max_streaming_bitrate: i32,
    pub max_static_bitrate: i32,
    pub direct_play_profiles: Vec<DirectPlayProfile>,
    pub transcoding_profiles: Vec<TranscodingProfile>,
    pub container_profiles: Vec<serde_json::Value>,
    pub codec_profiles: Vec<CodecProfile>,
    pub subtitle_profiles: Vec<SubtitleProfile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DirectPlayProfile {
    pub container: &'static str,
    #[serde(rename = "Type")]
    pub profile_type: &'static str,
    pub video_codec: String,
    pub audio_codec: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TranscodingProfile {
    pub container: &'static str,
    #[serde(rename = "Type")]
    pub profile_type: &'static str,
    pub video_codec: String,
    pub audio_codec: String,
    pub protocol: &'static str,
    pub context: &'static str,
    pub min_segments: i32,
    pub max_audio_channels: &'static str,
    pub break_on_non_key_frames: bool,
    pub enable_audio_vbr_encoding: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CodecProfile {
    #[serde(rename = "Type")]
    pub codec_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<&'static str>,
    pub conditions: Vec<ProfileCondition>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ProfileCondition {
    pub condition: &'static str,
    pub property: &'static str,
    pub value: Cow<'static, str>,
    pub is_required: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SubtitleProfile {
    pub format: &'static str,
    pub method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<&'static str>,
}

fn cond(
    condition: &'static str,
    property: &'static str,
    value: impl Into<Cow<'static, str>>,
) -> ProfileCondition {
    ProfileCondition {
        condition,
        property,
        value: value.into(),
        is_required: false,
    }
}

fn channels_str(channels: u8) -> &'static str {
    match channels {
        1 => "1",
        2 => "2",
        3 => "3",
        4 => "4",
        5 => "5",
        6 => "6",
        7 => "7",
        _ => "8",
    }
}

struct StackStrList<const N: usize> {
    items: [&'static str; N],
    len: usize,
}

impl<const N: usize> StackStrList<N> {
    fn new() -> Self {
        Self {
            items: [""; N],
            len: 0,
        }
    }

    fn push(&mut self, item: &'static str) {
        if self.len < N {
            self.items[self.len] = item;
            self.len += 1;
        }
    }

    fn push_unique(&mut self, item: &'static str) {
        if !self.items[..self.len].contains(&item) {
            self.push(item);
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn join(&self, sep: char) -> String {
        let slice = &self.items[..self.len];
        let cap: usize = slice.iter().map(|s| s.len()).sum::<usize>() + self.len.saturating_sub(1);
        let mut out = String::with_capacity(cap);
        for (i, s) in slice.iter().enumerate() {
            if i > 0 {
                out.push(sep);
            }
            out.push_str(s);
        }
        out
    }

    fn join_cow(&self, sep: char) -> Cow<'static, str> {
        if self.len == 1 {
            Cow::Borrowed(self.items[0])
        } else {
            Cow::Owned(self.join(sep))
        }
    }
}

pub fn clamp_jellyfin_bitrate(requested: Option<u64>) -> i32 {
    requested
        .unwrap_or(DEFAULT_MAX_STREAMING_BITRATE)
        .clamp(1, i32::MAX as u64) as i32
}

pub fn effective_max_audio_channels(caps: &ClientMediaCapabilities) -> u8 {
    if caps.max_audio_channels == 0 {
        2
    } else {
        caps.max_audio_channels.clamp(1, 8)
    }
}

fn hevc_range_types(v: &VideoCodecSupport) -> Cow<'static, str> {
    let mut ranges = StackStrList::<12>::new();
    ranges.push("SDR");
    let hdr = if v.hevc_main10 {
        v.effective_hevc_hdr()
    } else {
        CodecHdrSupport::default()
    };
    if hdr.hdr10 {
        ranges.push_unique("HDR10");
    }
    if hdr.hdr10_plus {
        ranges.push_unique("HDR10Plus");
    }
    if hdr.hlg {
        ranges.push_unique("HLG");
    }
    for &profile in &v.dolby_vision_hevc_profiles {
        match profile {
            5 => ranges.push_unique("DOVI"),
            7 => {
                if hdr.hdr10 {
                    ranges.push_unique("DOVIWithHDR10");
                    ranges.push_unique("DOVIWithEL");
                }
                if hdr.hdr10_plus {
                    ranges.push_unique("DOVIWithHDR10Plus");
                    ranges.push_unique("DOVIWithELHDR10Plus");
                }
                if hdr.hlg {
                    ranges.push_unique("DOVIWithHLG");
                }
                ranges.push_unique("DOVIWithSDR");
            }
            8 => {
                if hdr.hdr10 {
                    ranges.push_unique("DOVIWithHDR10");
                }
                if hdr.hdr10_plus {
                    ranges.push_unique("DOVIWithHDR10Plus");
                }
                if hdr.hlg {
                    ranges.push_unique("DOVIWithHLG");
                }
                ranges.push_unique("DOVIWithSDR");
            }
            _ => {}
        }
    }
    ranges.join_cow('|')
}

fn av1_range_types(v: &VideoCodecSupport) -> Cow<'static, str> {
    let mut ranges = StackStrList::<10>::new();
    ranges.push("SDR");
    let hdr = if v.av1_main10 {
        v.effective_av1_hdr()
    } else {
        CodecHdrSupport::default()
    };
    if hdr.hdr10 {
        ranges.push_unique("HDR10");
    }
    if hdr.hdr10_plus {
        ranges.push_unique("HDR10Plus");
    }
    if hdr.hlg {
        ranges.push_unique("HLG");
    }
    if v.dolby_vision_av1 {
        ranges.push_unique("DOVI");
        if hdr.hdr10 {
            ranges.push_unique("DOVIWithHDR10");
        }
        if hdr.hdr10_plus {
            ranges.push_unique("DOVIWithHDR10Plus");
        }
        if hdr.hlg {
            ranges.push_unique("DOVIWithHLG");
        }
        ranges.push_unique("DOVIWithSDR");
    }
    ranges.join_cow('|')
}

fn vp9_range_types(v: &VideoCodecSupport) -> Cow<'static, str> {
    let mut ranges = StackStrList::<4>::new();
    ranges.push("SDR");
    if v.vp9_profile2 {
        let hdr = v.effective_vp9_hdr();
        if hdr.hdr10 {
            ranges.push_unique("HDR10");
        }
        if hdr.hdr10_plus {
            ranges.push_unique("HDR10Plus");
        }
        if hdr.hlg {
            ranges.push_unique("HLG");
        }
    }
    ranges.join_cow('|')
}

/// Builds a Jellyfin 12.4 [`DeviceProfile`] reflecting browser decode capabilities.
/// When `burn_in_subtitles` is true, external subtitle delivery entries are omitted so Jellyfin
/// encodes the chosen subtitle directly into the video stream.
pub fn build_device_profile(
    caps: &ClientMediaCapabilities,
    max_streaming_bitrate: Option<u64>,
    burn_in_subtitles: bool,
) -> DeviceProfile {
    let max_bitrate = clamp_jellyfin_bitrate(max_streaming_bitrate);
    let max_channels = effective_max_audio_channels(caps);
    let max_channels_str = channels_str(max_channels);
    let v = &caps.video;
    let a = &caps.audio;

    let mut direct_play_profiles = Vec::with_capacity(5);

    if caps.containers.mp4 {
        let mut vc = StackStrList::<4>::new();
        if v.h264 {
            vc.push("h264");
        }
        if v.hevc {
            vc.push("hevc");
        }
        if v.av1 {
            vc.push("av1");
        }
        if v.vp9 {
            vc.push("vp9");
        }
        let mut ac = StackStrList::<7>::new();
        if a.aac {
            ac.push("aac");
        }
        if a.mp3_in_mp4 {
            ac.push("mp3");
        }
        if a.ac3 {
            ac.push("ac3");
        }
        if a.eac3 {
            ac.push("eac3");
        }
        if a.flac_in_mp4 {
            ac.push("flac");
        }
        if a.opus_in_mp4 {
            ac.push("opus");
        }
        if a.alac {
            ac.push("alac");
        }
        if !vc.is_empty() && !ac.is_empty() {
            direct_play_profiles.push(DirectPlayProfile {
                container: "mp4,m4v",
                profile_type: "Video",
                video_codec: vc.join(','),
                audio_codec: ac.join(','),
            });
        }
    }

    if caps.containers.webm {
        let mut vc = StackStrList::<3>::new();
        if v.vp8 {
            vc.push("vp8");
        }
        if v.vp9 {
            vc.push("vp9");
        }
        if v.av1 {
            vc.push("av1");
        }
        let mut ac = StackStrList::<2>::new();
        if a.opus {
            ac.push("opus");
        }
        if a.vorbis {
            ac.push("vorbis");
        }
        if !vc.is_empty() && !ac.is_empty() {
            direct_play_profiles.push(DirectPlayProfile {
                container: "webm",
                profile_type: "Video",
                video_codec: vc.join(','),
                audio_codec: ac.join(','),
            });
        }
    }

    if caps.containers.mkv {
        let mut vc = StackStrList::<7>::new();
        if v.h264 {
            vc.push("h264");
        }
        if v.hevc {
            vc.push("hevc");
        }
        if v.av1 {
            vc.push("av1");
        }
        if v.vp8 {
            vc.push("vp8");
        }
        if v.vp9 {
            vc.push("vp9");
        }
        if v.mpeg2 {
            vc.push("mpeg2video");
        }
        if v.vc1 {
            vc.push("vc1");
        }
        let mut ac = StackStrList::<12>::new();
        if a.aac {
            ac.push("aac");
        }
        if a.mp3 {
            ac.push("mp3");
        }
        if a.ac3 {
            ac.push("ac3");
        }
        if a.eac3 {
            ac.push("eac3");
        }
        if a.dts {
            ac.push("dts");
        }
        if a.truehd {
            ac.push("truehd");
        }
        if a.flac {
            ac.push("flac");
        }
        if a.alac {
            ac.push("alac");
        }
        if a.opus {
            ac.push("opus");
        }
        if a.vorbis {
            ac.push("vorbis");
        }
        if a.pcm {
            ac.push("pcm_s16le");
            ac.push("pcm_s24le");
        }
        if !vc.is_empty() && !ac.is_empty() {
            direct_play_profiles.push(DirectPlayProfile {
                container: "mkv",
                profile_type: "Video",
                video_codec: vc.join(','),
                audio_codec: ac.join(','),
            });
        }
    }

    if caps.containers.mov {
        let mut vc = StackStrList::<4>::new();
        if v.h264 {
            vc.push("h264");
        }
        if v.hevc {
            vc.push("hevc");
        }
        if v.av1 {
            vc.push("av1");
        }
        if v.vp9 {
            vc.push("vp9");
        }
        let mut ac = StackStrList::<7>::new();
        if a.aac {
            ac.push("aac");
        }
        if a.mp3_in_mp4 {
            ac.push("mp3");
        }
        if a.ac3 {
            ac.push("ac3");
        }
        if a.eac3 {
            ac.push("eac3");
        }
        if a.flac_in_mp4 {
            ac.push("flac");
        }
        if a.opus_in_mp4 {
            ac.push("opus");
        }
        if a.alac {
            ac.push("alac");
        }
        if !vc.is_empty() && !ac.is_empty() {
            direct_play_profiles.push(DirectPlayProfile {
                container: "mov",
                profile_type: "Video",
                video_codec: vc.join(','),
                audio_codec: ac.join(','),
            });
        }
    }

    if caps.containers.ts {
        let mut vc = StackStrList::<4>::new();
        if v.h264 {
            vc.push("h264");
        }
        if v.hevc {
            vc.push("hevc");
        }
        if v.mpeg2 {
            vc.push("mpeg2video");
        }
        if v.vc1 {
            vc.push("vc1");
        }
        let mut ac = StackStrList::<5>::new();
        if a.aac {
            ac.push("aac");
        }
        if a.mp3 {
            ac.push("mp3");
        }
        if a.ac3 {
            ac.push("ac3");
        }
        if a.eac3 {
            ac.push("eac3");
        }
        if a.dts {
            ac.push("dts");
        }
        if !vc.is_empty() && !ac.is_empty() {
            direct_play_profiles.push(DirectPlayProfile {
                container: "ts",
                profile_type: "Video",
                video_codec: vc.join(','),
                audio_codec: ac.join(','),
            });
        }
    }

    let mut transcoding_profiles = Vec::with_capacity(2);
    let hls = &caps.hls;
    let mut hls_vc = StackStrList::<3>::new();
    if hls.h264 {
        hls_vc.push("h264");
    }
    if hls.hevc {
        hls_vc.push("hevc");
    }
    if hls.av1 {
        hls_vc.push("av1");
    }
    if hls_vc.is_empty() {
        hls_vc.push("h264");
    }
    let mut hls_ac = StackStrList::<6>::new();
    if hls.aac {
        hls_ac.push("aac");
    }
    if hls.mp3 {
        hls_ac.push("mp3");
    }
    if hls.ac3 {
        hls_ac.push("ac3");
    }
    if hls.eac3 {
        hls_ac.push("eac3");
    }
    if hls.opus {
        hls_ac.push("opus");
    }
    if hls.flac {
        hls_ac.push("flac");
    }
    if hls_ac.is_empty() {
        hls_ac.push("aac");
    }

    if hls.mse_fmp4 || caps.native_hls_fmp4 || (!hls.mse_ts && !caps.native_hls) {
        transcoding_profiles.push(TranscodingProfile {
            container: "mp4",
            profile_type: "Video",
            video_codec: hls_vc.join(','),
            audio_codec: hls_ac.join(','),
            protocol: "hls",
            context: "Streaming",
            min_segments: 1,
            max_audio_channels: max_channels_str,
            break_on_non_key_frames: false,
            enable_audio_vbr_encoding: true,
        });
    }

    if hls.mse_ts || caps.native_hls {
        let ts_audio = if hls.mp3 { "aac,mp3" } else { "aac" };
        transcoding_profiles.push(TranscodingProfile {
            container: "ts",
            profile_type: "Video",
            video_codec: "h264".to_string(),
            audio_codec: ts_audio.to_string(),
            protocol: "hls",
            context: "Streaming",
            min_segments: 1,
            max_audio_channels: max_channels_str,
            break_on_non_key_frames: false,
            enable_audio_vbr_encoding: true,
        });
    }

    let mut codec_profiles = Vec::with_capacity(6);

    // H.264
    {
        let h264_profiles = if v.h264_high10 {
            "high|main|baseline|constrained baseline|high 10"
        } else {
            "high|main|baseline|constrained baseline"
        };
        let mut conditions = Vec::with_capacity(6);
        conditions.push(cond("EqualsAny", "VideoProfile", h264_profiles));
        conditions.push(cond("EqualsAny", "VideoRangeType", "SDR"));
        conditions.push(cond("NotEquals", "IsInterlaced", "true"));
        if v.h264_max_level > 0 {
            conditions.push(cond(
                "LessThanEqual",
                "VideoLevel",
                v.h264_max_level.to_string(),
            ));
        }
        if !v.anamorphic {
            conditions.push(cond("NotEquals", "IsAnamorphic", "true"));
        }
        if let Some(max_w) = caps.max_video_width {
            conditions.push(cond("LessThanEqual", "Width", max_w.to_string()));
        }
        codec_profiles.push(CodecProfile {
            codec_type: "Video",
            codec: Some("h264"),
            container: None,
            conditions,
        });
    }

    // HEVC
    if v.hevc || hls.hevc {
        let profiles = if v.hevc_main10 {
            "main|main 10"
        } else {
            "main"
        };
        let mut conditions = Vec::with_capacity(6);
        conditions.push(cond("EqualsAny", "VideoProfile", profiles));
        conditions.push(cond("EqualsAny", "VideoRangeType", hevc_range_types(v)));
        conditions.push(cond("NotEquals", "IsInterlaced", "true"));
        if v.hevc_max_level > 0 {
            conditions.push(cond(
                "LessThanEqual",
                "VideoLevel",
                v.hevc_max_level.to_string(),
            ));
        }
        if !v.anamorphic {
            conditions.push(cond("NotEquals", "IsAnamorphic", "true"));
        }
        if let Some(max_w) = caps.max_video_width {
            conditions.push(cond("LessThanEqual", "Width", max_w.to_string()));
        }
        codec_profiles.push(CodecProfile {
            codec_type: "Video",
            codec: Some("hevc"),
            container: None,
            conditions,
        });
    }

    // AV1
    if v.av1 || hls.av1 {
        let mut conditions = Vec::with_capacity(7);
        conditions.push(cond("EqualsAny", "VideoProfile", "main"));
        conditions.push(cond("EqualsAny", "VideoRangeType", av1_range_types(v)));
        conditions.push(cond("NotEquals", "IsInterlaced", "true"));
        if !v.av1_main10 {
            conditions.push(cond("LessThanEqual", "VideoBitDepth", "8"));
        }
        if v.av1_max_level > 0 {
            conditions.push(cond(
                "LessThanEqual",
                "VideoLevel",
                v.av1_max_level.to_string(),
            ));
        }
        if !v.anamorphic {
            conditions.push(cond("NotEquals", "IsAnamorphic", "true"));
        }
        if let Some(max_w) = caps.max_video_width {
            conditions.push(cond("LessThanEqual", "Width", max_w.to_string()));
        }
        codec_profiles.push(CodecProfile {
            codec_type: "Video",
            codec: Some("av1"),
            container: None,
            conditions,
        });
    }

    // VP9
    if v.vp9 {
        let mut conditions = Vec::with_capacity(4);
        conditions.push(cond("EqualsAny", "VideoRangeType", vp9_range_types(v)));
        conditions.push(cond("NotEquals", "IsInterlaced", "true"));
        if !v.anamorphic {
            conditions.push(cond("NotEquals", "IsAnamorphic", "true"));
        }
        if let Some(max_w) = caps.max_video_width {
            conditions.push(cond("LessThanEqual", "Width", max_w.to_string()));
        }
        codec_profiles.push(CodecProfile {
            codec_type: "Video",
            codec: Some("vp9"),
            container: None,
            conditions,
        });
    }

    // Global width cap across any remaining video codec (e.g. vp8, mpeg2video, vc1).
    if let Some(max_w) = caps.max_video_width {
        codec_profiles.push(CodecProfile {
            codec_type: "Video",
            codec: None,
            container: None,
            conditions: vec![cond("LessThanEqual", "Width", max_w.to_string())],
        });
    }

    // VideoAudio constraints.
    let mut audio_conditions = Vec::with_capacity(2);
    audio_conditions.push(cond("LessThanEqual", "AudioChannels", max_channels_str));
    if !caps.secondary_audio {
        audio_conditions.push(cond("Equals", "IsSecondaryAudio", "false"));
    }
    codec_profiles.push(CodecProfile {
        codec_type: "VideoAudio",
        codec: None,
        container: None,
        conditions: audio_conditions,
    });

    let mut subtitle_profiles = Vec::with_capacity(if burn_in_subtitles { 0 } else { 9 });
    if !burn_in_subtitles {
        // Always declare ass/ssa as External when not burning in: Jellyfin's StreamBuilder cannot
        // transcode ASS/SSA to VTT and would otherwise force burn-in, while McHub's text renderer
        // fetches plain-text cues from Stream.js when jassub is unavailable.
        for fmt in ["vtt", "subrip", "srt", "ass", "ssa"] {
            subtitle_profiles.push(SubtitleProfile {
                format: fmt,
                method: "External",
                container: None,
            });
        }
        if caps.subtitles.pgs {
            subtitle_profiles.push(SubtitleProfile {
                format: "pgssub",
                method: "External",
                container: None,
            });
        }
        if caps.subtitles.vobsub {
            for fmt in ["dvdsub", "vobsub"] {
                subtitle_profiles.push(SubtitleProfile {
                    format: fmt,
                    method: "External",
                    container: Some("mks"),
                });
            }
        }
        if caps.subtitles.dvb {
            subtitle_profiles.push(SubtitleProfile {
                format: "dvbsub",
                method: "External",
                container: None,
            });
        }
    }

    DeviceProfile {
        name: "McHub Web",
        max_streaming_bitrate: max_bitrate,
        max_static_bitrate: max_bitrate,
        direct_play_profiles,
        transcoding_profiles,
        container_profiles: Vec::new(),
        codec_profiles,
        subtitle_profiles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{
        AudioCodecSupport, ClientBrowserFamily, ContainerSupport, HlsSupport,
        SubtitleRendererSupport,
    };

    fn chrome_caps() -> ClientMediaCapabilities {
        ClientMediaCapabilities {
            browser: ClientBrowserFamily::Chromium,
            mse: true,
            max_audio_channels: 6,
            video: VideoCodecSupport {
                h264: true,
                h264_high10: true,
                h264_max_level: 52,
                av1: true,
                av1_main10: true,
                av1_max_level: 15,
                vp8: true,
                vp9: true,
                vp9_profile2: true,
                ..Default::default()
            },
            audio: AudioCodecSupport {
                aac: true,
                aac_he: true,
                mp3: true,
                mp3_in_mp4: true,
                flac: true,
                flac_in_mp4: true,
                opus: true,
                opus_in_mp4: true,
                vorbis: true,
                ..Default::default()
            },
            containers: ContainerSupport {
                mp4: true,
                webm: true,
                mkv: false,
                mov: false,
                ts: false,
            },
            hls: HlsSupport {
                mse_fmp4: true,
                mse_ts: true,
                h264: true,
                av1: true,
                aac: true,
                mp3: true,
                opus: true,
                flac: true,
                ..Default::default()
            },
            secondary_audio: false,
            subtitles: SubtitleRendererSupport {
                text: true,
                ass: true,
                pgs: true,
                vobsub: true,
                dvb: false,
            },
            ..Default::default()
        }
    }

    fn safari_caps() -> ClientMediaCapabilities {
        ClientMediaCapabilities {
            browser: ClientBrowserFamily::Safari,
            mse: true,
            native_hls: true,
            native_hls_fmp4: true,
            max_audio_channels: 6,
            video: VideoCodecSupport {
                h264: true,
                h264_max_level: 52,
                hevc: true,
                hevc_main10: true,
                hevc_max_level: 153,
                hdr10: true,
                hlg: true,
                dolby_vision_hevc_profiles: vec![5, 8],
                ..Default::default()
            },
            audio: AudioCodecSupport {
                aac: true,
                ac3: true,
                eac3: true,
                alac: true,
                flac: true,
                flac_in_mp4: true,
                mp3: true,
                mp3_in_mp4: true,
                ..Default::default()
            },
            containers: ContainerSupport {
                mp4: true,
                mov: true,
                ..Default::default()
            },
            hls: HlsSupport {
                mse_fmp4: true,
                h264: true,
                hevc: true,
                aac: true,
                ac3: true,
                eac3: true,
                mp3: true,
                flac: true,
                ..Default::default()
            },
            secondary_audio: true,
            subtitles: SubtitleRendererSupport {
                text: true,
                ass: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn firefox_caps() -> ClientMediaCapabilities {
        ClientMediaCapabilities {
            browser: ClientBrowserFamily::Firefox,
            mse: true,
            max_audio_channels: 2,
            max_video_width: Some(1920),
            video: VideoCodecSupport {
                h264: true,
                h264_max_level: 51,
                av1: true,
                vp8: true,
                vp9: true,
                ..Default::default()
            },
            audio: AudioCodecSupport {
                aac: true,
                mp3: true,
                mp3_in_mp4: true,
                opus: true,
                opus_in_mp4: true,
                vorbis: true,
                ..Default::default()
            },
            containers: ContainerSupport {
                mp4: true,
                webm: true,
                mkv: false,
                mov: false,
                ts: false,
            },
            hls: HlsSupport {
                mse_fmp4: true,
                mse_ts: false,
                h264: true,
                av1: true,
                aac: true,
                mp3: true,
                opus: true,
                ..Default::default()
            },
            secondary_audio: false,
            subtitles: SubtitleRendererSupport {
                text: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn chrome_profile_excludes_hevc_and_ac3_and_blocks_secondary_audio() {
        let profile = build_device_profile(&chrome_caps(), None, false);
        assert_eq!(profile.name, "McHub Web");
        assert_eq!(profile.max_streaming_bitrate, 120_000_000);
        let json = serde_json::to_value(&profile).unwrap();
        assert!(json.get("ResponseProfiles").is_none());

        let mp4 = profile
            .direct_play_profiles
            .iter()
            .find(|p| p.container == "mp4,m4v")
            .unwrap();
        assert!(mp4.video_codec.contains("h264"));
        assert!(mp4.video_codec.contains("av1"));
        assert!(!mp4.video_codec.contains("hevc"));
        assert!(!mp4.audio_codec.contains("ac3"));
        assert!(mp4.audio_codec.contains("opus"));
        assert!(mp4.audio_codec.contains("flac"));

        let h264 = profile
            .codec_profiles
            .iter()
            .find(|c| c.codec == Some("h264"))
            .unwrap();
        assert!(h264
            .conditions
            .iter()
            .any(|c| c.property == "VideoProfile" && c.value.contains("high 10")));
        assert!(h264
            .conditions
            .iter()
            .any(|c| c.property == "VideoLevel" && c.value == "52"));

        let audio = profile
            .codec_profiles
            .iter()
            .find(|c| c.codec_type == "VideoAudio")
            .unwrap();
        assert!(audio
            .conditions
            .iter()
            .any(|c| c.property == "IsSecondaryAudio" && c.value == "false"));

        assert!(profile
            .subtitle_profiles
            .iter()
            .any(|s| s.format == "pgssub"));
        assert!(profile
            .subtitle_profiles
            .iter()
            .any(|s| s.format == "dvdsub" && s.container == Some("mks")));
        assert!(profile
            .subtitle_profiles
            .iter()
            .any(|s| s.format == "vobsub" && s.container == Some("mks")));
        assert!(!profile
            .subtitle_profiles
            .iter()
            .any(|s| s.format == "dvbsub"));
        assert_eq!(profile.transcoding_profiles.len(), 2);
        assert_eq!(profile.transcoding_profiles[0].container, "mp4");
        assert_eq!(profile.transcoding_profiles[0].max_audio_channels, "6");
        assert_eq!(profile.transcoding_profiles[1].container, "ts");
    }

    #[test]
    fn safari_profile_enables_hevc_dovi_ac3_native_hls_and_secondary_audio() {
        let profile = build_device_profile(&safari_caps(), Some(40_000_000), false);
        assert_eq!(profile.max_streaming_bitrate, 40_000_000);
        let mp4 = profile
            .direct_play_profiles
            .iter()
            .find(|p| p.container == "mp4,m4v")
            .unwrap();
        assert!(mp4.video_codec.contains("hevc"));
        assert!(mp4.audio_codec.contains("ac3"));
        assert!(mp4.audio_codec.contains("eac3"));
        assert!(mp4.audio_codec.contains("alac"));
        assert!(profile
            .direct_play_profiles
            .iter()
            .any(|p| p.container == "mov"));
        assert_eq!(profile.transcoding_profiles.len(), 2);
        assert!(profile.transcoding_profiles[0].video_codec.contains("hevc"));

        let hevc = profile
            .codec_profiles
            .iter()
            .find(|c| c.codec == Some("hevc"))
            .unwrap();
        let range = hevc
            .conditions
            .iter()
            .find(|c| c.property == "VideoRangeType")
            .unwrap();
        assert!(range.value.contains("HDR10"));
        assert!(range.value.contains("HLG"));
        assert!(range.value.contains("DOVI"));
        assert!(range.value.contains("DOVIWithHDR10"));

        let audio = profile
            .codec_profiles
            .iter()
            .find(|c| c.codec_type == "VideoAudio")
            .unwrap();
        assert!(!audio
            .conditions
            .iter()
            .any(|c| c.property == "IsSecondaryAudio"));
    }

    #[test]
    fn firefox_profile_omits_mkv_ts_hls_and_applies_max_width() {
        let profile = build_device_profile(&firefox_caps(), Some(u64::MAX), false);
        assert_eq!(profile.max_streaming_bitrate, i32::MAX);
        assert!(!profile
            .direct_play_profiles
            .iter()
            .any(|p| p.container == "mkv"));
        assert_eq!(profile.transcoding_profiles.len(), 1);
        assert_eq!(profile.transcoding_profiles[0].container, "mp4");
        assert!(profile
            .codec_profiles
            .iter()
            .filter(|c| c.codec_type == "Video")
            .all(|c| c
                .conditions
                .iter()
                .any(|cond| cond.property == "Width" && cond.value == "1920")));
        assert!(profile
            .subtitle_profiles
            .iter()
            .any(|s| s.format == "ass" && s.method == "External"));
        assert!(profile
            .subtitle_profiles
            .iter()
            .any(|s| s.format == "ssa" && s.method == "External"));
    }

    #[test]
    fn burn_in_mode_omits_external_subtitle_profiles() {
        let profile = build_device_profile(&chrome_caps(), None, true);
        assert!(profile.subtitle_profiles.is_empty());
    }

    #[test]
    fn per_codec_hdr_does_not_leak_av1_or_vp9_hdr_into_hevc() {
        let mut caps = chrome_caps();
        caps.video.hevc = true;
        caps.video.hevc_main10 = true;
        caps.video.hevc_max_level = 153;
        caps.video.hdr10 = true;
        caps.video.hdr10_plus = true;
        caps.video.hlg = true;
        caps.video.hevc_hdr = Some(CodecHdrSupport::default());
        caps.video.av1_hdr = Some(CodecHdrSupport {
            hdr10: true,
            hdr10_plus: true,
            hlg: true,
        });
        caps.video.vp9_hdr = Some(CodecHdrSupport {
            hdr10: true,
            hdr10_plus: false,
            hlg: true,
        });

        let profile = build_device_profile(&caps, None, false);
        let range_for = |codec: &str| {
            profile
                .codec_profiles
                .iter()
                .find(|c| c.codec == Some(codec))
                .unwrap()
                .conditions
                .iter()
                .find(|c| c.property == "VideoRangeType")
                .unwrap()
                .value
                .clone()
        };

        assert_eq!(range_for("hevc"), "SDR");
        assert_eq!(range_for("av1"), "SDR|HDR10|HDR10Plus|HLG");
        assert_eq!(range_for("vp9"), "SDR|HDR10|HLG");
    }
}
