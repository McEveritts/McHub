//! The demo broadcast: a short clip repeated for ever as DASH with a rewindable window, so live
//! playback can be tried and tested without YouTube.
//!
//! Each embedded track is a fragmented MP4 whose fragments last [`SEGMENT_SECS`]. A segment is
//! one of those fragments with its number and its time rewritten.

use super::unix_to_iso;
use std::ops::Range;
use std::sync::OnceLock;

/// Manifest name below `/api/hub/tube/demo-media/{id}/`.
pub const MANIFEST: &str = "live.mpd";
pub const SEGMENT_SECS: u64 = 4;
/// How far the viewer may rewind.
pub const WINDOW_SECS: u64 = 2 * 3_600;
/// How far behind the broadcast players are asked to stay.
pub const DELAY_SECS: u64 = 3 * SEGMENT_SECS;

struct Track {
    name: &'static str,
    bytes: &'static [u8],
    mime: &'static str,
    /// Ticks per second in this track.
    timescale: u64,
}

const TRACKS: [Track; 2] = [
    Track {
        name: "video",
        bytes: include_bytes!("../../assets/demo-player/demo-live-video.mp4"),
        mime: "video/mp4",
        timescale: 12_288,
    },
    Track {
        name: "audio",
        bytes: include_bytes!("../../assets/demo-player/demo-live-audio.mp4"),
        mime: "audio/mp4",
        timescale: 48_000,
    },
];

/// Where the parts of a track are.
struct Layout {
    init: Range<usize>,
    fragments: Vec<Fragment>,
}

struct Fragment {
    range: Range<usize>,
    /// Position of the `mfhd` sequence number, relative to the fragment.
    number_at: usize,
    /// Position of the 64-bit `tfdt` time, relative to the fragment.
    time_at: usize,
    time: u64,
}

/// The boxes directly inside `bytes`: kind and contents.
fn boxes(bytes: &[u8], within: Range<usize>) -> Vec<([u8; 4], Range<usize>)> {
    let mut found = Vec::new();
    let mut at = within.start;
    while let Some(head) = bytes.get(at..at + 8).filter(|_| at + 8 <= within.end) {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if size < 8 || at + size > within.end {
            break;
        }
        found.push(([head[4], head[5], head[6], head[7]], at + 8..at + size));
        at += size;
    }
    found
}

fn child(bytes: &[u8], within: &Range<usize>, kind: &[u8; 4]) -> Option<Range<usize>> {
    boxes(bytes, within.clone())
        .into_iter()
        .find(|(k, _)| k == kind)
        .map(|(_, range)| range)
}

fn layout_of(bytes: &[u8]) -> Layout {
    let top = boxes(bytes, 0..bytes.len());
    let init_end = top
        .iter()
        .find(|(kind, _)| kind == b"moov")
        .map_or(0, |(_, range)| range.end);
    let mut fragments = Vec::new();
    for pair in top.windows(2) {
        let [(first, moof), (second, mdat)] = pair else {
            continue;
        };
        if first != b"moof" || second != b"mdat" {
            continue;
        }
        let start = moof.start - 8;
        let number = child(bytes, moof, b"mfhd");
        let time = child(bytes, moof, b"traf").and_then(|traf| child(bytes, &traf, b"tfdt"));
        // Version 1 of `tfdt` holds a 64-bit time.
        let (Some(number), Some(time)) = (number, time.filter(|t| bytes[t.start] == 1)) else {
            continue;
        };
        let time_at = time.start + 4;
        let Some(raw) = bytes.get(time_at..time_at + 8) else {
            continue;
        };
        fragments.push(Fragment {
            range: start..mdat.end,
            number_at: number.start + 4 - start,
            time_at: time_at - start,
            time: raw
                .iter()
                .fold(0, |time, byte| (time << 8) | u64::from(*byte)),
        });
    }
    Layout {
        init: 0..init_end,
        fragments,
    }
}

fn layouts() -> &'static [Layout; 2] {
    static LAYOUTS: OnceLock<[Layout; 2]> = OnceLock::new();
    LAYOUTS.get_or_init(|| [layout_of(TRACKS[0].bytes), layout_of(TRACKS[1].bytes)])
}

/// The broadcast began a whole window before it was first looked at, so all of it can be
/// rewound to right away.
pub fn started_at(now: i64) -> i64 {
    static STARTED: OnceLock<i64> = OnceLock::new();
    *STARTED.get_or_init(|| now - WINDOW_SECS as i64)
}

fn segment(track: usize, number: u64) -> Option<Vec<u8>> {
    let layout = &layouts()[track];
    let count = layout.fragments.len() as u64;
    let round = number.checked_div(count)?;
    let fragment = &layout.fragments[(number % count) as usize];
    let mut out = TRACKS[track].bytes[fragment.range.clone()].to_vec();
    let time = round * count * SEGMENT_SECS * TRACKS[track].timescale + fragment.time;
    let label = u32::try_from(number).unwrap_or(u32::MAX);
    out[fragment.number_at..fragment.number_at + 4].copy_from_slice(&label.to_be_bytes());
    out[fragment.time_at..fragment.time_at + 8].copy_from_slice(&time.to_be_bytes());
    Some(out)
}

/// How many segments have been broadcast by `now`.
fn on_air_segments(now: i64) -> u64 {
    u64::try_from(now - started_at(now)).unwrap_or(0) / SEGMENT_SECS
}

/// Lists its segments one by one like the manifests of real broadcasts.
fn manifest(now: i64) -> String {
    let iso = |at: i64| unix_to_iso(at).unwrap_or_default();
    let count = on_air_segments(now).clamp(1, WINDOW_SECS / SEGMENT_SECS);
    let first = on_air_segments(now).saturating_sub(count);
    let (time, more_segments) = (first * SEGMENT_SECS, count - 1);
    let (start, now) = (iso(started_at(now)), iso(now));
    let set = |name: &str, mime: &str, more: &str, representation: &str| {
        format!(
            r#"<AdaptationSet contentType="{name}" mimeType="{mime}" segmentAlignment="true" startWithSAP="1"{more}><SegmentTemplate timescale="1" startNumber="{first}" initialization="live-{name}-init.mp4" media="live-{name}-$Number$.m4s"><SegmentTimeline><S t="{time}" d="{SEGMENT_SECS}" r="{more_segments}"/></SegmentTimeline></SegmentTemplate>{representation}</AdaptationSet>"#
        )
    };
    let video = set(
        "video",
        TRACKS[0].mime,
        "",
        r#"<Representation id="video" bandwidth="80000" codecs="avc1.64001f" width="640" height="360" frameRate="24"/>"#,
    );
    let audio = set(
        "audio",
        TRACKS[1].mime,
        r#" lang="en""#,
        r#"<Representation id="audio" bandwidth="33000" codecs="mp4a.40.2" audioSamplingRate="48000"/>"#,
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" profiles="urn:mpeg:dash:profile:isoff-live:2011" type="dynamic" availabilityStartTime="{start}" publishTime="{now}" minimumUpdatePeriod="PT{update}S" timeShiftBufferDepth="PT{WINDOW_SECS}S" suggestedPresentationDelay="PT{DELAY_SECS}S" minBufferTime="PT{SEGMENT_SECS}S"><Period id="0" start="PT0S">{video}{audio}</Period><UTCTiming schemeIdUri="urn:mpeg:dash:utc:direct:2014" value="{now}"/></MPD>"#,
        update = 2 * SEGMENT_SECS,
    )
}

/// A file of the broadcast at `now`: contents, type and how it may be cached. `None` for
/// unknown names and for segments that haven't been broadcast yet.
pub fn file(name: &str, now: i64) -> Option<(Vec<u8>, &'static str, &'static str)> {
    if name == MANIFEST {
        return Some((
            manifest(now).into_bytes(),
            "application/dash+xml",
            "no-store",
        ));
    }
    let (track, part) = name.strip_prefix("live-")?.split_once('-')?;
    let index = TRACKS.iter().position(|t| t.name == track)?;
    let bytes = if part == "init.mp4" {
        TRACKS[index].bytes[layouts()[index].init.clone()].to_vec()
    } else {
        let number: u64 = part.strip_suffix(".m4s")?.parse().ok()?;
        if number >= on_air_segments(now) {
            return None;
        }
        segment(index, number)?
    };
    Some((bytes, TRACKS[index].mime, "private, max-age=3600"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time_and_number(bytes: &[u8]) -> (u64, u32) {
        let layout = layout_of(bytes);
        let fragment = &layout.fragments[0];
        let at = fragment.number_at;
        let number = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        (fragment.time, number)
    }

    #[test]
    fn both_tracks_repeat_without_a_seam() {
        for (index, track) in TRACKS.iter().enumerate() {
            let layout = &layouts()[index];
            assert_eq!(layout.fragments.len(), 6, "{}", track.name);
            for number in [1u64, 5, 6, 7, 1_800, 90_000] {
                let (time, label) = time_and_number(&segment(index, number).unwrap());
                assert_eq!(u64::from(label), number);
                let expected = number * SEGMENT_SECS * track.timescale;
                let off = time.abs_diff(expected) as f64 / track.timescale as f64;
                assert!(off < 0.1, "{} segment {number} is {off} s off", track.name);
            }
        }
    }

    #[test]
    fn only_what_has_been_broadcast_is_served() {
        let now = started_at(super::super::now_unix()) + WINDOW_SECS as i64;
        let newest = WINDOW_SECS / SEGMENT_SECS - 1;
        assert!(file(&format!("live-video-{newest}.m4s"), now).is_some());
        assert!(file(&format!("live-video-{}.m4s", newest + 1), now).is_none());
        assert!(file("live-video-0.m4s", now).is_some());
        for name in [
            "live-video-x.m4s",
            "live-text-0.m4s",
            "live-video-.m4s",
            "live--init.mp4",
            "../live.mpd",
            "",
        ] {
            assert!(file(name, now).is_none(), "{name}");
        }
        let (init, mime, _) = file("live-audio-init.mp4", now).unwrap();
        assert_eq!(mime, "audio/mp4");
        assert_eq!(&init[4..8], b"ftyp");
        assert!(!boxes(&init, 0..init.len())
            .iter()
            .any(|(kind, _)| kind == b"moof"));
    }

    #[test]
    fn the_manifest_describes_a_rewindable_broadcast() {
        let now = super::super::now_unix();
        let (xml, mime, cache) = file(MANIFEST, now).unwrap();
        let xml = String::from_utf8(xml).unwrap();
        assert_eq!(mime, "application/dash+xml");
        assert_eq!(cache, "no-store");
        for part in [
            r#"type="dynamic""#,
            r#"timeShiftBufferDepth="PT7200S""#,
            r#"media="live-video-$Number$.m4s""#,
            r#"media="live-audio-$Number$.m4s""#,
            "UTCTiming",
        ] {
            assert!(xml.contains(part), "{part} missing in {xml}");
        }
    }

    #[test]
    fn the_whole_window_is_listed_and_moves_on() {
        let start = started_at(super::super::now_unix());
        let listed = |since: u64| {
            let (xml, ..) = file(MANIFEST, start + (WINDOW_SECS + since) as i64).unwrap();
            String::from_utf8(xml).unwrap()
        };
        let fresh = listed(0);
        assert!(fresh.contains(r#"startNumber="0""#));
        assert!(fresh.contains(r#"<S t="0" d="4" r="1799"/>"#), "{fresh}");
        let later = listed(41);
        assert!(later.contains(r#"startNumber="10""#));
        assert!(later.contains(r#"<S t="40" d="4" r="1799"/>"#), "{later}");
    }
}
