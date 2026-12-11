//! Pure formatting, timeline calculation, and grouping helpers for the native player UI.

use mchub_models::{
    ticks_to_secs, MediaSegmentKind, PlayerChapter, PlayerQueueEntry, SubtitleRenderer,
    TrickplayManifest,
};

use crate::player::{AspectMode, QualityPreference, SegmentAction};

/// Unicode minus sign (`−`) matching AetherFlow typography.
pub const MINUS: char = '\u{2212}';

/// Format media timeline seconds as `M:SS` or `H:MM:SS`.
pub fn format_time(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Format remaining playback time with a leading typographic minus (`−30:16`).
pub fn format_remaining(position_secs: f64, duration_secs: f64) -> String {
    let rem = if position_secs.is_finite() && duration_secs.is_finite() {
        (duration_secs - position_secs).max(0.0)
    } else {
        0.0
    };
    format!("{MINUS}{}", format_time(rem))
}

/// Human-spoken duration for screen-reader `aria-valuetext`.
pub fn format_time_spoken(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    let mut parts = Vec::with_capacity(3);
    if hours > 0 {
        parts.push(if hours == 1 {
            "1 hour".to_string()
        } else {
            format!("{hours} hours")
        });
    }
    if minutes > 0 {
        parts.push(if minutes == 1 {
            "1 minute".to_string()
        } else {
            format!("{minutes} minutes")
        });
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(if seconds == 1 {
            "1 second".to_string()
        } else {
            format!("{seconds} seconds")
        });
    }
    parts.join(" ")
}

/// Compact runtime string from Jellyfin ticks (`42m`, `2h 4m`, `45s`).
pub fn format_duration_short(ticks: i64) -> String {
    let secs = ticks_to_secs(ticks);
    if !secs.is_finite() || secs <= 0.0 {
        return String::new();
    }
    let total = secs.round() as u64;
    if total < 60 {
        return format!("{total}s");
    }
    let mins = (total / 60) as u32;
    crate::api::format_runtime(mins)
}

/// Format bits-per-second into a readable bitrate (`8.4 Mbps`, `640 kbps`).
pub fn format_bitrate(bps: u64) -> String {
    format_bitrate_f64(bps as f64)
}

pub fn format_bitrate_f64(bps: f64) -> String {
    if !bps.is_finite() || bps <= 0.0 {
        return "—".to_string();
    }
    if bps >= 1_000_000.0 {
        let mbps = bps / 1_000_000.0;
        if (mbps - mbps.round()).abs() < 0.05 && mbps >= 10.0 {
            format!("{} Mbps", mbps.round() as u64)
        } else {
            format!("{mbps:.1} Mbps")
        }
    } else if bps >= 1_000.0 {
        format!("{} kbps", (bps / 1_000.0).round() as u64)
    } else {
        format!("{} bps", bps.round() as u64)
    }
}

/// Label for a playback speed inside the speed picker menu.
pub fn format_rate_label(rate: f64) -> String {
    if (rate - 1.0).abs() < 0.005 {
        "Normal".to_string()
    } else {
        format_rate_chip(rate)
    }
}

/// Compact multiplier label for chips and summaries (`1×`, `1.25×`, `1.5×`).
pub fn format_rate_chip(rate: f64) -> String {
    let rounded = (rate * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 0.005 {
        format!("{}×", rounded.round() as i64)
    } else if (rounded * 10.0 - (rounded * 10.0).round()).abs() < 0.05 {
        format!("{rounded:.1}×")
    } else {
        format!("{rounded:.2}×")
    }
}

/// Format subtitle offset seconds with explicit sign (`0.0 s`, `+0.3 s`, `−0.5 s`).
pub fn format_offset(secs: f64) -> String {
    let snapped = if secs.is_finite() {
        (secs * 10.0).round() / 10.0
    } else {
        0.0
    };
    if snapped.abs() < 0.05 {
        "0.0 s".to_string()
    } else if snapped > 0.0 {
        format!("+{snapped:.1} s")
    } else {
        format!("{MINUS}{:.1} s", snapped.abs())
    }
}

/// Action label for the floating skip-segment button.
pub fn segment_skip_label(kind: MediaSegmentKind) -> &'static str {
    match kind {
        MediaSegmentKind::Intro => "Skip intro",
        MediaSegmentKind::Recap => "Skip recap",
        MediaSegmentKind::Outro => "Skip credits",
        MediaSegmentKind::Preview => "Skip preview",
        MediaSegmentKind::Commercial => "Skip ad",
        MediaSegmentKind::Unknown => "Skip segment",
    }
}

/// Short human name for a segment kind (tooltips and settings rows).
pub fn segment_kind_label(kind: MediaSegmentKind) -> &'static str {
    match kind {
        MediaSegmentKind::Intro => "Intro",
        MediaSegmentKind::Recap => "Recap",
        MediaSegmentKind::Outro => "Credits",
        MediaSegmentKind::Preview => "Preview",
        MediaSegmentKind::Commercial => "Commercial",
        MediaSegmentKind::Unknown => "Segment",
    }
}

/// CSS `data-kind` token for a media segment band on the seek bar.
pub fn segment_kind_attr(kind: MediaSegmentKind) -> &'static str {
    match kind {
        MediaSegmentKind::Intro => "intro",
        MediaSegmentKind::Recap => "recap",
        MediaSegmentKind::Outro => "outro",
        MediaSegmentKind::Preview => "preview",
        MediaSegmentKind::Commercial => "commercial",
        MediaSegmentKind::Unknown => "unknown",
    }
}

/// Label for a configurable per-segment behaviour choice.
pub fn segment_action_label(action: SegmentAction) -> &'static str {
    match action {
        SegmentAction::Ask => "Ask",
        SegmentAction::Skip => "Skip",
        SegmentAction::Ignore => "Ignore",
    }
}

/// Primary name for an aspect-ratio presentation mode.
pub fn aspect_label(aspect: AspectMode) -> &'static str {
    match aspect {
        AspectMode::Auto => "Auto",
        AspectMode::Cover => "Cover",
        AspectMode::Fill => "Fill",
    }
}

/// Friendly helper line describing an aspect-ratio mode.
pub fn aspect_hint(aspect: AspectMode) -> &'static str {
    match aspect {
        AspectMode::Auto => "Fit whole picture inside the screen",
        AspectMode::Cover => "Fill the screen and trim the edges",
        AspectMode::Fill => "Stretch picture to fill the screen",
    }
}

/// CSS `data-aspect` value for `<video>`.
pub fn aspect_attr(aspect: AspectMode) -> &'static str {
    match aspect {
        AspectMode::Auto => "auto",
        AspectMode::Cover => "cover",
        AspectMode::Fill => "fill",
    }
}

/// Short summary label for the active quality setting.
pub fn quality_summary(quality: QualityPreference) -> String {
    match quality {
        QualityPreference::Auto => "Auto".to_string(),
        QualityPreference::MaxBitrate(bps) => mchub_models::PLAYER_QUALITY_PRESETS
            .iter()
            .find(|(preset, _)| *preset == bps)
            .map(|(_, label)| (*label).to_string())
            .unwrap_or_else(|| format_bitrate(bps)),
    }
}

/// Optional compact renderer badge shown beside non-plain-text subtitle tracks.
pub fn subtitle_renderer_badge(renderer: SubtitleRenderer) -> Option<&'static str> {
    match renderer {
        SubtitleRenderer::Text => None,
        SubtitleRenderer::Ass => Some("ASS"),
        SubtitleRenderer::Bitmap => Some("Bitmap"),
        SubtitleRenderer::BurnIn => Some("Burn-in"),
        SubtitleRenderer::Unsupported => Some("Unsupported"),
    }
}

/// Find the chapter containing `secs` (or `None` when the list is empty).
pub fn chapter_at(chapters: &[PlayerChapter], secs: f64) -> Option<&PlayerChapter> {
    let mut found = None;
    for chapter in chapters {
        if ticks_to_secs(chapter.start_ticks) <= secs + 0.25 {
            found = Some(chapter);
        } else {
            break;
        }
    }
    found
}

/// Concise episode code like `"S1 E3"` (or `None` when episode number is absent).
pub fn episode_code(season: Option<u32>, episode: Option<u32>, spaced_dot: bool) -> Option<String> {
    match (season, episode) {
        (Some(s), Some(e)) if spaced_dot => Some(format!("S{s} · E{e}")),
        (Some(s), Some(e)) => Some(format!("S{s} E{e}")),
        (None, Some(e)) => Some(format!("E{e}")),
        _ => None,
    }
}

/// Compact badge rendered inside placeholder thumbnails (`"E02"`).
pub fn episode_short_badge(episode: Option<u32>, fallback_index: usize) -> String {
    match episode {
        Some(n) => format!("E{n:02}"),
        None => format!("{:02}", fallback_index + 1),
    }
}

/// Split a channel label shaped like `"101 · McHub News"` into `(Some("101"), "McHub News")`.
pub fn split_channel_title(title: &str) -> (Option<&str>, &str) {
    if let Some((num, rest)) = title.split_once(" · ") {
        let trimmed = num.trim();
        if !trimmed.is_empty() && trimmed.len() <= 8 {
            return (Some(trimmed), rest.trim());
        }
    }
    (None, title)
}

/// Group an ordered queue of episodes by `season_number` while preserving first-seen order.
pub fn group_episodes_by_season(
    episodes: &[PlayerQueueEntry],
) -> Vec<(Option<u32>, Vec<PlayerQueueEntry>)> {
    let mut groups: Vec<(Option<u32>, Vec<PlayerQueueEntry>)> = Vec::new();
    for entry in episodes {
        if let Some((_, bucket)) = groups.iter_mut().find(|(s, _)| *s == entry.season_number) {
            bucket.push(entry.clone());
        } else {
            groups.push((entry.season_number, vec![entry.clone()]));
        }
    }
    groups
}

/// Display heading for a grouped season bucket.
pub fn season_heading(season: Option<u32>) -> String {
    match season {
        Some(0) => "Specials".to_string(),
        Some(n) => format!("Season {n}"),
        None => "Episodes".to_string(),
    }
}

/// Progress ratio clamped to `0.0..=1.0`, or `None` when the range is invalid.
pub fn progress_ratio(start: f64, end: f64, current: f64) -> Option<f64> {
    if !start.is_finite() || !end.is_finite() || !current.is_finite() || end <= start {
        return None;
    }
    Some(((current - start) / (end - start)).clamp(0.0, 1.0))
}

/// Single cropped trickplay sprite tile ready for CSSOM single-property bindings.
#[derive(Clone, Debug, PartialEq)]
pub struct TrickplayTile {
    pub sheet_url: String,
    pub display_w: u32,
    pub display_h: u32,
    pub bg_w: f64,
    pub bg_h: f64,
    pub bg_x: f64,
    pub bg_y: f64,
}

/// Compute the sprite sheet URL and crop offsets for `secs`, scaled cleanly to fit the tooltip.
pub fn trickplay_tile(
    manifest: &TrickplayManifest,
    secs: f64,
    max_display_width: u32,
) -> Option<TrickplayTile> {
    if manifest.width == 0
        || manifest.height == 0
        || manifest.tile_width == 0
        || manifest.tile_height == 0
        || manifest.thumbnail_count == 0
        || manifest.interval_ms == 0
        || manifest.sheet_url_template.is_empty()
    {
        return None;
    }
    let clamped_secs = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    let raw_index = ((clamped_secs * 1000.0) / f64::from(manifest.interval_ms)).floor() as u64;
    let index = raw_index.min(u64::from(manifest.thumbnail_count - 1)) as u32;
    let per_sheet = manifest.tile_width.saturating_mul(manifest.tile_height);
    if per_sheet == 0 {
        return None;
    }
    let sheet_index = index / per_sheet;
    let within_sheet = index % per_sheet;
    let col = within_sheet % manifest.tile_width;
    let row = within_sheet / manifest.tile_width;

    let display_w = manifest.width.min(max_display_width.max(1));
    let scale = f64::from(display_w) / f64::from(manifest.width);
    let display_h = (f64::from(manifest.height) * scale).round().max(1.0) as u32;

    Some(TrickplayTile {
        sheet_url: manifest
            .sheet_url_template
            .replace("{index}", &sheet_index.to_string()),
        display_w,
        display_h,
        bg_w: f64::from(manifest.width * manifest.tile_width) * scale,
        bg_h: f64::from(manifest.height * manifest.tile_height) * scale,
        bg_x: f64::from(col * manifest.width) * scale,
        bg_y: f64::from(row * manifest.height) * scale,
    })
}

/// Clamp a seek-bar tooltip center offset (px) inside the track width so it never clips.
pub fn clamp_tooltip_px(ratio: f64, track_width: f64, half_tip_width: f64) -> f64 {
    if !track_width.is_finite() || track_width <= 0.0 {
        return 0.0;
    }
    let r = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let raw = r * track_width;
    if track_width <= half_tip_width * 2.0 {
        track_width * 0.5
    } else {
        raw.clamp(half_tip_width, track_width - half_tip_width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_media_timestamps_and_remaining() {
        assert_eq!(format_time(-5.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(62.9), "1:02");
        assert_eq!(format_time(734.0), "12:14");
        assert_eq!(format_time(3665.0), "1:01:05");
        assert_eq!(format_remaining(734.0, 2550.0), "\u{2212}30:16");
        assert_eq!(format_remaining(3000.0, 2550.0), "\u{2212}0:00");
        assert_eq!(format_time_spoken(734.0), "12 minutes 14 seconds");
        assert_eq!(format_time_spoken(3601.0), "1 hour 1 second");
    }

    #[test]
    fn formats_rates_bitrates_and_offsets() {
        assert_eq!(format_rate_label(1.0), "Normal");
        assert_eq!(format_rate_label(1.25), "1.25×");
        assert_eq!(format_rate_chip(2.0), "2×");
        assert_eq!(format_bitrate(8_400_000), "8.4 Mbps");
        assert_eq!(format_bitrate(42_000_000), "42 Mbps");
        assert_eq!(format_bitrate(640_000), "640 kbps");
        assert_eq!(format_offset(0.0), "0.0 s");
        assert_eq!(format_offset(0.3), "+0.3 s");
        assert_eq!(format_offset(-1.2), "\u{2212}1.2 s");
    }

    #[test]
    fn calculates_trickplay_sheet_and_crop() {
        let manifest = TrickplayManifest {
            width: 320,
            height: 180,
            tile_width: 5,
            tile_height: 5,
            thumbnail_count: 30,
            interval_ms: 10_000,
            sheet_url_template: "/api/hub/media/x/trickplay/320/{index}.jpg".into(),
        };
        let first = trickplay_tile(&manifest, 0.0, 320).unwrap();
        assert_eq!(first.sheet_url, "/api/hub/media/x/trickplay/320/0.jpg");
        assert_eq!((first.bg_x, first.bg_y), (0.0, 0.0));

        // Index 27 -> sheet 1, within 2 -> row 0, col 2.
        let second_sheet = trickplay_tile(&manifest, 275.0, 160).unwrap();
        assert_eq!(
            second_sheet.sheet_url,
            "/api/hub/media/x/trickplay/320/1.jpg"
        );
        assert_eq!((second_sheet.display_w, second_sheet.display_h), (160, 90));
        assert_eq!((second_sheet.bg_w, second_sheet.bg_h), (800.0, 450.0));
        assert_eq!((second_sheet.bg_x, second_sheet.bg_y), (320.0, 0.0));

        // Past the end clamps to thumbnail_count - 1 = 29 (sheet 1, row 0, col 4).
        let clamped = trickplay_tile(&manifest, 9999.0, 320).unwrap();
        assert_eq!(clamped.bg_x, 4.0 * 320.0);
    }

    #[test]
    fn groups_episodes_preserving_season_order() {
        let mk = |id: &str, s: Option<u32>| PlayerQueueEntry {
            id: id.into(),
            season_number: s,
            ..PlayerQueueEntry::default()
        };
        let grouped = group_episodes_by_season(&[
            mk("a", Some(1)),
            mk("b", Some(1)),
            mk("c", Some(2)),
            mk("d", Some(0)),
        ]);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].0, Some(1));
        assert_eq!(grouped[0].1.len(), 2);
        assert_eq!(grouped[1].0, Some(2));
        assert_eq!(grouped[2].0, Some(0));
    }

    #[test]
    fn splits_channel_title_and_clamps_tooltip() {
        assert_eq!(
            split_channel_title("101 · McHub News"),
            (Some("101"), "McHub News")
        );
        assert_eq!(split_channel_title("News"), (None, "News"));
        assert_eq!(clamp_tooltip_px(0.0, 1000.0, 80.0), 80.0);
        assert_eq!(clamp_tooltip_px(1.0, 1000.0, 80.0), 920.0);
        assert_eq!(clamp_tooltip_px(0.5, 100.0, 80.0), 50.0);
    }

    #[test]
    fn computes_clamped_progress_ratio() {
        assert_eq!(progress_ratio(10.0, 10.0, 10.0), None);
        assert_eq!(progress_ratio(100.0, 200.0, 50.0), Some(0.0));
        assert_eq!(progress_ratio(100.0, 200.0, 150.0), Some(0.5));
        assert_eq!(progress_ratio(100.0, 200.0, 250.0), Some(1.0));
    }
}
