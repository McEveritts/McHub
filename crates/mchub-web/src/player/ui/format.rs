//! Pure formatting, timeline calculation, quality filtering, and grouping helpers for the player UI.

use std::collections::HashMap;

use mchub_models::{
    ticks_to_secs, MediaSegmentKind, PlayerChapter, PlayerItem, PlayerQueueEntry, SubtitleRenderer,
    TrickplayManifest, PLAYER_QUALITY_PRESETS,
};

use crate::player::{AspectMode, QualityPreference, SegmentAction, SegmentActions, SleepTimerMode};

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
/// Uses floored whole seconds so elapsed + remaining always equals the floored duration.
pub fn format_remaining(position_secs: f64, duration_secs: f64) -> String {
    let rem = if position_secs.is_finite() && duration_secs.is_finite() {
        let dur_whole = duration_secs.max(0.0).floor();
        let pos_whole = position_secs.clamp(0.0, dur_whole).floor();
        (dur_whole - pos_whole).max(0.0)
    } else {
        0.0
    };
    format!("{MINUS}{}", format_time(rem))
}

/// Compute the wall-clock epoch milliseconds when playback will finish, accounting for rate.
pub fn compute_end_epoch_ms(
    position_secs: f64,
    duration_secs: f64,
    playback_rate: f64,
    now_ms: f64,
) -> Option<f64> {
    if !now_ms.is_finite() || !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    let pos = if position_secs.is_finite() {
        position_secs.clamp(0.0, duration_secs)
    } else {
        0.0
    };
    let rem_secs = (duration_secs - pos).max(0.0);
    let rate = if playback_rate.is_finite() && playback_rate >= 0.05 {
        playback_rate
    } else {
        1.0
    };
    let end_ms = now_ms + (rem_secs / rate) * 1000.0;
    end_ms.is_finite().then_some(end_ms)
}

#[cfg(target_arch = "wasm32")]
fn build_locale_clock_formatter() -> Option<js_sys::Function> {
    let opts = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&opts, &"hour".into(), &"numeric".into());
    let _ = js_sys::Reflect::set(&opts, &"minute".into(), &"2-digit".into());
    let locales = js_sys::Array::new();
    Some(js_sys::Intl::DateTimeFormat::new(&locales, &opts).format())
}

#[cfg(target_arch = "wasm32")]
pub fn format_locale_clock(epoch_ms: f64) -> String {
    use wasm_bindgen::JsValue;

    thread_local! {
        static CLOCK_FMT: Option<js_sys::Function> = build_locale_clock_formatter();
    }

    let formatted = CLOCK_FMT.with(|fmt| {
        let func = fmt.as_ref()?;
        let res = func
            .call1(&JsValue::UNDEFINED, &JsValue::from_f64(epoch_ms))
            .ok()?;
        let text = res.as_string()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    });
    if let Some(text) = formatted {
        return text;
    }
    let date = js_sys::Date::new(&JsValue::from_f64(epoch_ms));
    format!("{:02}:{:02}", date.get_hours(), date.get_minutes())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn format_locale_clock(epoch_ms: f64) -> String {
    let total_mins = ((epoch_ms / 60_000.0).floor() as i64).rem_euclid(24 * 60);
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    format!("{hours:02}:{mins:02}")
}

/// Format just the local wall-clock completion time (`"9:45 PM"` / `"21:45"`),
/// returning `None` when duration is unknown/zero or inputs are non-finite.
pub fn format_end_clock(
    position_secs: f64,
    duration_secs: f64,
    playback_rate: f64,
    now_ms: f64,
) -> Option<String> {
    compute_end_epoch_ms(position_secs, duration_secs, playback_rate, now_ms)
        .map(format_locale_clock)
}

/// Format the local wall-clock completion time (`"Ends at 9:45 PM"` / `"Ends at 21:45"`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn format_ends_at(
    position_secs: f64,
    duration_secs: f64,
    playback_rate: f64,
    now_ms: f64,
) -> String {
    match format_end_clock(position_secs, duration_secs, playback_rate, now_ms) {
        Some(clock) => format!("Ends at {clock}"),
        None => "Ends at —".to_string(),
    }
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
    if !rate.is_finite() || rate <= 0.0 || (rate - 1.0).abs() < 0.005 {
        "Normal".to_string()
    } else {
        format_rate_chip(rate)
    }
}

/// Compact multiplier label for chips and summaries (`1×`, `1.25×`, `1.5×`).
pub fn format_rate_chip(rate: f64) -> String {
    if !rate.is_finite() || rate <= 0.0 {
        return "1×".to_string();
    }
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

/// Label for a configurable per-segment behavior choice.
pub fn segment_action_label(action: SegmentAction) -> &'static str {
    match action {
        SegmentAction::Ask => "Ask",
        SegmentAction::Skip => "Skip",
        SegmentAction::Ignore => "Ignore",
    }
}

/// Concise summary for the Skip segments row in Settings (`Ask`, `Auto`, `Off`, or `Custom`).
pub fn segment_actions_summary(actions: SegmentActions) -> &'static str {
    let all = [
        actions.intro,
        actions.recap,
        actions.outro,
        actions.preview,
        actions.commercial,
    ];
    if all.iter().all(|a| *a == SegmentAction::Ask) {
        "Ask"
    } else if all.iter().all(|a| *a == SegmentAction::Skip) {
        "Auto"
    } else if all.iter().all(|a| *a == SegmentAction::Ignore) {
        "Off"
    } else {
        "Custom"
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

/// Convert `"20 Mbps · 1080p"` from `PLAYER_QUALITY_PRESETS` into resolution-first `"1080p · 20 Mbps"`.
pub fn flip_quality_preset_label(raw: &str) -> String {
    if let Some((rate, res)) = raw.split_once(" · ") {
        format!("{} · {}", res.trim(), rate.trim())
    } else {
        raw.to_string()
    }
}

/// Nominal vertical resolution of a `PLAYER_QUALITY_PRESETS` label.
pub fn preset_tier_height(raw: &str) -> u32 {
    if raw.contains("4K") {
        2160
    } else if raw.contains("1080p") {
        1080
    } else if raw.contains("720p") {
        720
    } else if raw.contains("480p") {
        480
    } else if raw.contains("360p") {
        360
    } else {
        0
    }
}

/// Infer standard tier height from source dimensions (handles cropped cinema aspect ratios like 1920×800).
pub fn inferred_source_tier_height(width: Option<u32>, height: Option<u32>) -> Option<u32> {
    let from_w = width.filter(|w| *w > 0).map(|w| (w * 9).div_ceil(16));
    let from_h = height.filter(|h| *h > 0);
    let eff = match (from_w, from_h) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    Some(if eff >= 1800 {
        2160
    } else if eff >= 900 {
        1080
    } else if eff >= 600 {
        720
    } else if eff >= 420 {
        480
    } else {
        360
    })
}

/// One filtered, resolution-first entry for the Quality submenu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityOption {
    pub bps: u64,
    pub label: String,
    pub is_original: bool,
}

/// Filter `PLAYER_QUALITY_PRESETS` against source resolution, format resolution-first labels,
/// and flag the source's own tier as `Original`.
pub fn quality_options(
    source_dims: Option<(u32, u32)>,
    source_bitrate: Option<u64>,
    current: QualityPreference,
) -> Vec<QualityOption> {
    let source_tier = source_dims.and_then(|(w, h)| inferred_source_tier_height(Some(w), Some(h)));
    let current_bps = match current {
        QualityPreference::Auto => None,
        QualityPreference::MaxBitrate(bps) => Some(bps),
    };

    let filtered: Vec<(u64, u32, String)> = PLAYER_QUALITY_PRESETS
        .into_iter()
        .filter_map(|(bps, raw)| {
            let h = preset_tier_height(raw);
            if let Some(max_h) = source_tier {
                if h > max_h && current_bps != Some(bps) {
                    return None;
                }
            }
            Some((bps, h, flip_quality_preset_label(raw)))
        })
        .collect();

    // Pick the source's own tier to mark "Original":
    // Prefer the lowest preset >= source_bitrate within the source's resolution tier
    // (falling back to the highest preset in that tier if source bitrate exceeds all presets).
    let original_bps: Option<u64> = source_tier.and_then(|tier_h| {
        let in_tier: Vec<u64> = filtered
            .iter()
            .filter(|(_, h, _)| *h == tier_h)
            .map(|(bps, _, _)| *bps)
            .collect();
        if in_tier.is_empty() {
            return None;
        }
        if let Some(src_bps) = source_bitrate.filter(|b| *b > 0) {
            in_tier
                .iter()
                .rev()
                .copied()
                .find(|bps| *bps >= src_bps)
                .or_else(|| in_tier.first().copied())
        } else {
            in_tier.first().copied()
        }
    });

    filtered
        .into_iter()
        .map(|(bps, _, label)| QualityOption {
            bps,
            label,
            is_original: original_bps == Some(bps),
        })
        .collect()
}

/// Short summary label for the active quality setting.
pub fn quality_summary(quality: QualityPreference) -> String {
    match quality {
        QualityPreference::Auto => "Auto".to_string(),
        QualityPreference::MaxBitrate(bps) => PLAYER_QUALITY_PRESETS
            .iter()
            .find(|(preset, _)| *preset == bps)
            .map(|(_, label)| flip_quality_preset_label(label))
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

fn strip_suffix_ascii_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() <= suffix.len() {
        return None;
    }
    let idx = s.len() - suffix.len();
    if s.is_char_boundary(idx) && s[idx..].eq_ignore_ascii_case(suffix) {
        Some(&s[..idx])
    } else {
        None
    }
}

/// Drop redundant trailing codec/burn-in tokens from a subtitle track label when a badge
/// already displays the same renderer (e.g. `"Japanese · Signs & Songs · ASS"` + `ASS` badge).
pub fn clean_subtitle_label(display_title: &str, badge: Option<&str>) -> String {
    let trimmed = display_title.trim();
    let Some(badge_text) = badge else {
        return trimmed.to_string();
    };
    let lower_badge = badge_text.to_ascii_lowercase();
    let aliases: &[&str] = match lower_badge.as_str() {
        "ass" => &["ass", "ssa"],
        "burn-in" => &["burn-in", "burn in"],
        "bitmap" => &["bitmap"],
        "unsupported" => &["unsupported"],
        _ => &[],
    };

    let mut cur = trimmed;
    loop {
        let mut stripped = None;
        for alias in aliases {
            let paren = format!("({alias})");
            if let Some(rest) = strip_suffix_ascii_ci(cur, &paren).map(str::trim_end) {
                if !rest.is_empty() {
                    stripped = Some(rest);
                    break;
                }
            }
            for sep in [" · ", " - ", " / "] {
                let suffix = format!("{sep}{alias}");
                if let Some(rest) = strip_suffix_ascii_ci(cur, &suffix).map(str::trim_end) {
                    if !rest.is_empty() {
                        stripped = Some(rest);
                        break;
                    }
                }
            }
            if stripped.is_some() {
                break;
            }
        }
        match stripped {
            Some(next) => cur = next,
            None => break,
        }
    }
    cur.to_string()
}

/// Find the index of the chapter containing `secs` via binary search
/// (or `None` when the list is empty or `secs` precedes the first chapter).
pub fn chapter_index_at(chapters: &[PlayerChapter], secs: f64) -> Option<usize> {
    if chapters.is_empty() || secs.is_nan() {
        return None;
    }
    let cutoff = secs + 0.25;
    let idx = chapters.partition_point(|ch| ticks_to_secs(ch.start_ticks) <= cutoff);
    idx.checked_sub(1)
}

/// Find the chapter containing `secs` (or `None` when the list is empty).
pub fn chapter_at(chapters: &[PlayerChapter], secs: f64) -> Option<&PlayerChapter> {
    chapter_index_at(chapters, secs).and_then(|idx| chapters.get(idx))
}

/// Zero-padded episode code matching Home cards (`"S02E04"`, or `"E04"` without season).
pub fn format_episode_code_padded(season: Option<u32>, episode: Option<u32>) -> Option<String> {
    match (season, episode) {
        (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
        (None, Some(e)) => Some(format!("E{e:02}")),
        _ => None,
    }
}

/// Format the display subtitle for a `PlayerItem`, preferring zero-padded `S02E04` codes
/// when season/episode numbers are available.
pub fn format_item_subtitle(item: &PlayerItem) -> Option<String> {
    let raw_sub = item
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(ch) = item
        .channel_number
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        return Some(match raw_sub {
            Some(s) => format!("Ch {ch} · {s}"),
            None => format!("Channel {ch}"),
        });
    }
    if let Some(code) = format_episode_code_padded(item.season_number, item.episode_number) {
        let series = item
            .series_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return Some(match series {
            Some(s) => format!("{s} · {code}"),
            None => code,
        });
    }
    raw_sub.map(str::to_string)
}

/// [`format_item_subtitle`] split into `(lead, episode_code)` so a narrow header can
/// truncate the series name while the trailing episode code stays readable.
pub fn format_item_subtitle_parts(item: &PlayerItem) -> Option<(String, Option<String>)> {
    let has_channel = item
        .channel_number
        .as_deref()
        .map(str::trim)
        .is_some_and(|c| !c.is_empty());
    if !has_channel {
        if let Some(code) = format_episode_code_padded(item.season_number, item.episode_number) {
            let series = item
                .series_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return Some(match series {
                Some(s) => (s.to_string(), Some(code)),
                None => (code, None),
            });
        }
    }
    format_item_subtitle(item).map(|s| (s, None))
}

/// Concise episode code like `"S1 E3"` (or `None` when episode number is absent).
#[allow(dead_code)]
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
    let mut idx_by_season: HashMap<Option<u32>, usize> = HashMap::new();
    for entry in episodes {
        if let Some(&idx) = idx_by_season.get(&entry.season_number) {
            groups[idx].1.push(entry.clone());
        } else {
            let idx = groups.len();
            idx_by_season.insert(entry.season_number, idx);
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
    let index = raw_index.min(u64::from(manifest.thumbnail_count - 1));
    let tile_w = u64::from(manifest.tile_width);
    let tile_h = u64::from(manifest.tile_height);
    let per_sheet = tile_w.checked_mul(tile_h)?;
    if per_sheet == 0 {
        return None;
    }
    let sheet_index = index / per_sheet;
    let within_sheet = index % per_sheet;
    let col = within_sheet % tile_w;
    let row = within_sheet / tile_w;

    let display_w = manifest.width.min(max_display_width.max(1));
    let scale = f64::from(display_w) / f64::from(manifest.width);
    let display_h = (f64::from(manifest.height) * scale).round().max(1.0) as u32;

    Some(TrickplayTile {
        sheet_url: manifest
            .sheet_url_template
            .replace("{index}", &sheet_index.to_string()),
        display_w,
        display_h,
        bg_w: f64::from(manifest.width) * f64::from(manifest.tile_width) * scale,
        bg_h: f64::from(manifest.height) * f64::from(manifest.tile_height) * scale,
        bg_x: (col as f64) * f64::from(manifest.width) * scale,
        bg_y: (row as f64) * f64::from(manifest.height) * scale,
    })
}

/// Larger seek step used when Shift is held with Left/Right arrow keys.
pub fn shifted_skip_secs(base_secs: u32) -> u32 {
    if base_secs < 30 {
        30
    } else {
        base_secs.saturating_mul(2).min(300)
    }
}

/// True when `word` appears in `haystack` as a whole ASCII word (case-insensitive).
pub fn contains_whole_word_ci(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let h = haystack.to_ascii_lowercase();
    let w = word.to_ascii_lowercase();
    let hb = h.as_bytes();
    let mut start = 0;
    while let Some(rel) = h[start..].find(&w) {
        let idx = start + rel;
        let end = idx + w.len();
        let left_ok = idx == 0 || !hb[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == hb.len() || !hb[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Compute the CSS `right` offset (px) that centers a wide popover menu above its trigger button,
/// clamped within the stage insets and clear of any docked right-hand side panel.
pub fn compute_anchored_menu_right(
    stage_width: f64,
    btn_center_from_right: f64,
    menu_width: f64,
    panel_width: f64,
    inset: f64,
) -> f64 {
    if !stage_width.is_finite()
        || !btn_center_from_right.is_finite()
        || !menu_width.is_finite()
        || !panel_width.is_finite()
        || !inset.is_finite()
        || stage_width <= 0.0
    {
        return inset.max(0.0);
    }
    let min_right = panel_width.max(0.0) + inset.max(0.0);
    let max_right = (stage_width - menu_width.max(0.0) - inset.max(0.0)).max(min_right);
    let ideal = btn_center_from_right - menu_width.max(0.0) * 0.5;
    ideal.clamp(min_right, max_right)
}

/// Common ISO-639-2/B 3-letter language codes for Jellyfin remote subtitle search.
pub const SUBTITLE_SEARCH_LANGUAGES: &[(&str, &str)] = &[
    ("eng", "English"),
    ("spa", "Spanish"),
    ("fre", "French"),
    ("ger", "German"),
    ("ita", "Italian"),
    ("por", "Portuguese"),
    ("jpn", "Japanese"),
    ("kor", "Korean"),
    ("chi", "Chinese"),
    ("ara", "Arabic"),
    ("dut", "Dutch"),
    ("pol", "Polish"),
    ("rus", "Russian"),
    ("swe", "Swedish"),
    ("nor", "Norwegian"),
    ("dan", "Danish"),
    ("fin", "Finnish"),
    ("tur", "Turkish"),
    ("hin", "Hindi"),
    ("vie", "Vietnamese"),
    ("tha", "Thai"),
    ("heb", "Hebrew"),
    ("gre", "Greek"),
    ("cze", "Czech"),
    ("hun", "Hungarian"),
    ("rum", "Romanian"),
    ("ukr", "Ukrainian"),
    ("ind", "Indonesian"),
];

/// Map a Jellyfin user's preferred subtitle language string (ISO-639-1, 639-2/T, or 639-2/B)
/// onto one of [`SUBTITLE_SEARCH_LANGUAGES`], falling back to `"eng"`.
pub fn default_subtitle_search_language(pref: Option<&str>) -> &'static str {
    let raw = pref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split(['-', '_']).next().unwrap_or(s).to_ascii_lowercase());
    let Some(code) = raw else {
        return "eng";
    };
    let normalized = match code.as_str() {
        "en" | "eng" => "eng",
        "es" | "spa" => "spa",
        "fr" | "fra" | "fre" => "fre",
        "de" | "deu" | "ger" => "ger",
        "it" | "ita" => "ita",
        "pt" | "por" => "por",
        "ja" | "jpn" => "jpn",
        "ko" | "kor" => "kor",
        "zh" | "zho" | "chi" => "chi",
        "ar" | "ara" => "ara",
        "nl" | "nld" | "dut" => "dut",
        "pl" | "pol" => "pol",
        "ru" | "rus" => "rus",
        "sv" | "swe" => "swe",
        "no" | "nb" | "nn" | "nor" => "nor",
        "da" | "dan" => "dan",
        "fi" | "fin" => "fin",
        "tr" | "tur" => "tur",
        "hi" | "hin" => "hin",
        "vi" | "vie" => "vie",
        "th" | "tha" => "tha",
        "he" | "iw" | "heb" => "heb",
        "el" | "ell" | "gre" => "gre",
        "cs" | "ces" | "cze" => "cze",
        "hu" | "hun" => "hun",
        "ro" | "ron" | "rum" => "rum",
        "uk" | "ukr" => "ukr",
        "id" | "ind" => "ind",
        _ => "eng",
    };
    SUBTITLE_SEARCH_LANGUAGES
        .iter()
        .find(|(c, _)| *c == normalized)
        .map_or("eng", |(c, _)| *c)
}

/// Format remaining sleep timer seconds as `M:SS` or `H:MM:SS`.
pub fn format_sleep_countdown(secs: u32) -> String {
    format_time(f64::from(secs))
}

/// Summary label for the Settings menu's Sleep timer row.
pub fn sleep_timer_summary(mode: SleepTimerMode, remaining_secs: Option<u32>) -> String {
    match mode {
        SleepTimerMode::Off => "Off".to_string(),
        SleepTimerMode::Minutes(mins) => match remaining_secs {
            Some(secs) => format_sleep_countdown(secs),
            None => format!("{mins} min"),
        },
        SleepTimerMode::EndOfEpisode => "End of episode".to_string(),
    }
}

/// Compact pill text shown in the OSD while the sleep timer is active (`None` when `Off`).
pub fn sleep_timer_chip_label(mode: SleepTimerMode, remaining_secs: Option<u32>) -> Option<String> {
    match mode {
        SleepTimerMode::Off => None,
        SleepTimerMode::Minutes(mins) => Some(match remaining_secs {
            Some(secs) => format_sleep_countdown(secs),
            None => format!("{mins}m"),
        }),
        SleepTimerMode::EndOfEpisode => Some("End of ep".to_string()),
    }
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
        // Fractional resume seconds must stay consistent: 2:02 watched + 7:58 left == 10:00.
        assert_eq!(format_time(122.4), "2:02");
        assert_eq!(format_remaining(122.4, 600.0), "\u{2212}7:58");
        assert_eq!(format_remaining(122.9, 600.9), "\u{2212}7:58");
        assert_eq!(format_time_spoken(734.0), "12 minutes 14 seconds");
        assert_eq!(format_time_spoken(3601.0), "1 hour 1 second");
    }

    #[test]
    fn formats_rates_bitrates_and_offsets() {
        assert_eq!(format_rate_label(1.0), "Normal");
        assert_eq!(format_rate_label(f64::NAN), "Normal");
        assert_eq!(format_rate_label(1.25), "1.25×");
        assert_eq!(format_rate_chip(2.0), "2×");
        assert_eq!(format_rate_chip(f64::NAN), "1×");
        assert_eq!(format_rate_chip(f64::INFINITY), "1×");
        assert_eq!(format_rate_chip(-1.0), "1×");
        assert_eq!(format_bitrate(8_400_000), "8.4 Mbps");
        assert_eq!(format_bitrate(42_000_000), "42 Mbps");
        assert_eq!(format_bitrate(640_000), "640 kbps");
        assert_eq!(format_offset(0.0), "0.0 s");
        assert_eq!(format_offset(0.3), "+0.3 s");
        assert_eq!(format_offset(-1.2), "\u{2212}1.2 s");
    }

    #[test]
    fn computes_ends_at_accounting_for_rate() {
        // 3600s remaining at 2.0x = 1800s wall time (30 min)
        let now = 10.0 * 3600.0 * 1000.0; // 10:00 UTC
        let end = compute_end_epoch_ms(0.0, 3600.0, 2.0, now).unwrap();
        assert_eq!(end, now + 1800.0 * 1000.0);
        assert_eq!(format_ends_at(0.0, 3600.0, 2.0, now), "Ends at 10:30");
    }

    #[test]
    fn filters_quality_presets_and_marks_original() {
        let opts = quality_options(Some((1920, 1080)), Some(8_400_000), QualityPreference::Auto);
        assert!(!opts.iter().any(|o| o.label.starts_with("4K")));
        assert_eq!(opts[0].label, "1080p · 40 Mbps");
        let orig: Vec<_> = opts.iter().filter(|o| o.is_original).collect();
        assert_eq!(orig.len(), 1);
        assert_eq!(orig[0].label, "1080p · 10 Mbps");
        assert_eq!(
            quality_summary(QualityPreference::MaxBitrate(20_000_000)),
            "1080p · 20 Mbps"
        );
    }

    #[test]
    fn cleans_redundant_subtitle_codec_suffixes() {
        assert_eq!(clean_subtitle_label("English · SRT", None), "English · SRT");
        assert_eq!(
            clean_subtitle_label("Japanese · Signs & Songs · ASS", Some("ASS")),
            "Japanese · Signs & Songs"
        );
        assert_eq!(
            clean_subtitle_label("Korean · DVD (burn-in)", Some("Burn-in")),
            "Korean · DVD"
        );
        assert_eq!(clean_subtitle_label("ASS", Some("ASS")), "ASS");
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

        // Large values must widen before multiplying instead of overflowing u32.
        let huge = TrickplayManifest {
            width: 100_000,
            height: 100_000,
            tile_width: 100_000,
            tile_height: 2,
            thumbnail_count: 10,
            interval_ms: 1_000,
            sheet_url_template: "/t/{index}.jpg".into(),
        };
        let tile = trickplay_tile(&huge, 2.0, 220).unwrap();
        assert!(tile.bg_w.is_finite() && tile.bg_w > 0.0);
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
        assert_eq!(clamp_tooltip_px(0.5, 1000.0, 80.0), 500.0);
    }

    #[test]
    fn computes_clamped_progress_ratio() {
        assert_eq!(progress_ratio(10.0, 10.0, 10.0), None);
        assert_eq!(progress_ratio(100.0, 200.0, 50.0), Some(0.0));
        assert_eq!(progress_ratio(100.0, 200.0, 150.0), Some(0.5));
        assert_eq!(progress_ratio(100.0, 200.0, 250.0), Some(1.0));
    }

    #[test]
    fn matches_whole_words_case_insensitively() {
        assert!(contains_whole_word_ci("English (SDH) · SRT", "SDH"));
        assert!(contains_whole_word_ci("English Forced · PGS", "forced"));
        assert!(contains_whole_word_ci("Japanese · ASS · Full", "ASS"));
        assert!(!contains_whole_word_ci("Classical French", "ASS"));
        assert!(!contains_whole_word_ci("Enforced captions", "forced"));
        assert!(!contains_whole_word_ci("English · SRT", ""));
    }

    #[test]
    fn anchors_wide_menus_above_trigger_and_clears_docked_panel() {
        // 1440px stage, CC button center 327px from right edge, 336px menu, no panel.
        assert_eq!(
            compute_anchored_menu_right(1440.0, 327.0, 336.0, 0.0, 16.0),
            159.0
        );
        // Trigger near far-right edge clamps to inset (16px).
        assert_eq!(
            compute_anchored_menu_right(1440.0, 60.0, 336.0, 0.0, 16.0),
            16.0
        );
        // Docked 380px panel clamps minimum right edge to 396px.
        assert_eq!(
            compute_anchored_menu_right(1440.0, 440.0, 336.0, 380.0, 16.0),
            396.0
        );
        // Trigger centered clear of panel centers menu without colliding.
        assert_eq!(
            compute_anchored_menu_right(1440.0, 707.0, 336.0, 380.0, 16.0),
            539.0
        );
        // Trigger near left edge clamps to keep left edge >= inset.
        assert_eq!(
            compute_anchored_menu_right(1440.0, 1400.0, 336.0, 0.0, 16.0),
            1088.0
        );
    }

    #[test]
    fn computes_shifted_skip_lengths() {
        assert_eq!(shifted_skip_secs(5), 30);
        assert_eq!(shifted_skip_secs(10), 30);
        assert_eq!(shifted_skip_secs(15), 30);
        assert_eq!(shifted_skip_secs(30), 60);
        assert_eq!(shifted_skip_secs(60), 120);
    }

    #[test]
    fn normalizes_subtitle_search_languages_and_formats_sleep_timer() {
        assert_eq!(default_subtitle_search_language(None), "eng");
        assert_eq!(default_subtitle_search_language(Some("")), "eng");
        assert_eq!(default_subtitle_search_language(Some("en-US")), "eng");
        assert_eq!(default_subtitle_search_language(Some("es")), "spa");
        assert_eq!(default_subtitle_search_language(Some("fra")), "fre");
        assert_eq!(default_subtitle_search_language(Some("deu")), "ger");
        assert_eq!(default_subtitle_search_language(Some("jpn")), "jpn");
        assert_eq!(default_subtitle_search_language(Some("unknown")), "eng");

        assert_eq!(sleep_timer_summary(SleepTimerMode::Off, None), "Off");
        assert_eq!(
            sleep_timer_summary(SleepTimerMode::Minutes(30), Some(1799)),
            "29:59"
        );
        assert_eq!(
            sleep_timer_summary(SleepTimerMode::Minutes(90), Some(5400)),
            "1:30:00"
        );
        assert_eq!(
            sleep_timer_summary(SleepTimerMode::EndOfEpisode, None),
            "End of episode"
        );
        assert_eq!(sleep_timer_chip_label(SleepTimerMode::Off, None), None);
        assert_eq!(
            sleep_timer_chip_label(SleepTimerMode::Minutes(15), Some(65)),
            Some("1:05".into())
        );
        assert_eq!(
            sleep_timer_chip_label(SleepTimerMode::EndOfEpisode, None),
            Some("End of ep".into())
        );
    }

    #[test]
    fn formats_end_clock_padded_episode_codes_and_chapters() {
        use mchub_models::secs_to_ticks;

        let now = 10.0 * 3600.0 * 1000.0;
        assert_eq!(
            format_end_clock(0.0, 3600.0, 2.0, now),
            Some("10:30".to_string())
        );
        assert_eq!(format_end_clock(0.0, 0.0, 1.0, now), None);
        assert_eq!(format_end_clock(0.0, f64::NAN, 1.0, now), None);

        assert_eq!(
            format_episode_code_padded(Some(2), Some(4)),
            Some("S02E04".to_string())
        );
        assert_eq!(
            format_episode_code_padded(Some(12), Some(15)),
            Some("S12E15".to_string())
        );
        assert_eq!(
            format_episode_code_padded(None, Some(4)),
            Some("E04".to_string())
        );
        assert_eq!(format_episode_code_padded(Some(2), None), None);

        let chapters = vec![
            PlayerChapter {
                name: "Opening".into(),
                start_ticks: secs_to_ticks(0.0),
                image_url: None,
            },
            PlayerChapter {
                name: "Middle".into(),
                start_ticks: secs_to_ticks(120.0),
                image_url: None,
            },
            PlayerChapter {
                name: "Credits".into(),
                start_ticks: secs_to_ticks(600.0),
                image_url: None,
            },
        ];
        assert_eq!(chapter_index_at(&chapters, 0.0), Some(0));
        assert_eq!(chapter_index_at(&chapters, 119.5), Some(0));
        assert_eq!(chapter_index_at(&chapters, 119.8), Some(1));
        assert_eq!(chapter_index_at(&chapters, 700.0), Some(2));
        assert_eq!(chapter_index_at(&chapters, f64::NAN), None);
        assert_eq!(
            chapter_at(&chapters, 120.0).map(|c| c.name.as_str()),
            Some("Middle")
        );

        assert_eq!(segment_actions_summary(SegmentActions::default()), "Ask");
        let all_skip = SegmentActions {
            intro: SegmentAction::Skip,
            outro: SegmentAction::Skip,
            recap: SegmentAction::Skip,
            preview: SegmentAction::Skip,
            commercial: SegmentAction::Skip,
        };
        assert_eq!(segment_actions_summary(all_skip), "Auto");
        let all_ignore = SegmentActions {
            intro: SegmentAction::Ignore,
            outro: SegmentAction::Ignore,
            recap: SegmentAction::Ignore,
            preview: SegmentAction::Ignore,
            commercial: SegmentAction::Ignore,
        };
        assert_eq!(segment_actions_summary(all_ignore), "Off");
        let custom = SegmentActions {
            intro: SegmentAction::Skip,
            ..SegmentActions::default()
        };
        assert_eq!(segment_actions_summary(custom), "Custom");
    }
}
