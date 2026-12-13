//! Subtitle loading, normalisation, cue scheduling, jassub (ASS), libbitsub (bitmap), and iOS
//! native-fullscreen `<track>` handling (§7.6).

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use std::collections::HashMap;

#[cfg(target_arch = "wasm32")]
use gloo_timers::callback::Timeout;
#[cfg(target_arch = "wasm32")]
use leptos::prelude::*;
use mchub_models::ticks_to_secs;
#[cfg(target_arch = "wasm32")]
use mchub_models::{PlayerSubtitleTrack, SubtitleRenderer};
use serde::Deserialize;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::closure::Closure;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::{JsCast, JsValue};
#[cfg(target_arch = "wasm32")]
use web_sys::{HtmlCanvasElement, HtmlVideoElement};

#[cfg(target_arch = "wasm32")]
use crate::api;

#[cfg(target_arch = "wasm32")]
use super::bridge;
use super::controller::{AspectMode, SubtitleCue};
#[cfg(target_arch = "wasm32")]
use super::controller::{PlayerController, PlayerDom};

const MIN_BOUNDARY_DELAY_MS: f64 = 16.0;
const MAX_BOUNDARY_DELAY_MS: f64 = 60_000.0;

#[derive(Debug, Default, Deserialize)]
struct TrackEventsPayload {
    #[serde(rename = "TrackEvents", alias = "track_events", default)]
    track_events: Vec<RawTrackEvent>,
}

#[derive(Debug, Default, Deserialize)]
struct RawTrackEvent {
    #[serde(rename = "Id", alias = "id", default)]
    id: String,
    #[serde(rename = "Text", alias = "text", default)]
    text: String,
    #[serde(rename = "StartPositionTicks", alias = "start_position_ticks", default)]
    start_position_ticks: i64,
    #[serde(rename = "EndPositionTicks", alias = "end_position_ticks", default)]
    end_position_ticks: i64,
}

#[inline]
fn trim_trailing_line_ws(out: &mut String) {
    while let Some(ch) = out.chars().next_back() {
        if ch == '\n' || !ch.is_whitespace() {
            break;
        }
        out.pop();
    }
}

#[inline]
fn finish_line(out: &mut String) {
    trim_trailing_line_ws(out);
    if !out.is_empty() {
        out.push('\n');
    }
}

#[inline]
fn finalize_lines(out: &mut String) {
    trim_trailing_line_ws(out);
    while out.ends_with('\n') {
        out.pop();
    }
}

/// Normalise untrusted subtitle cue text to plain text with `\n` line breaks (§3.9, §7.6).
///
/// - Converts `\r\n`, `\r`, ASS `\N`, ASS `\n`, and HTML `<br>` / `<br/>` tags to `\n`.
/// - Converts ASS `\h` hard spaces to regular spaces.
/// - Strips ASS `{...}` override blocks (leaving unmatched `{` intact).
/// - Strips HTML-like tags (`<i>`, `</i>`, `<font ...>`, `<!-- ... -->`) while keeping ordinary
///   comparisons like `x < y > z` untouched.
pub(crate) fn normalize_cue_text(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let has_special = bytes
        .iter()
        .any(|&b| matches!(b, b'\r' | b'\\' | b'{' | b'<'));

    // Fast path for plain cues without CR, ASS escapes/overrides, or HTML tags.
    if !has_special {
        if !bytes.contains(&b'\n') {
            let trimmed = raw.trim_end();
            return if trimmed.trim().is_empty() {
                String::new()
            } else {
                trimmed.to_string()
            };
        }
        let mut out = String::with_capacity(raw.len());
        let mut first = true;
        for line in raw.split('\n') {
            if !first {
                finish_line(&mut out);
            }
            first = false;
            out.push_str(line);
        }
        finalize_lines(&mut out);
        return out;
    }

    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    let mut chunk_start = 0;
    let len = bytes.len();

    while i < len {
        match bytes[i] {
            b'\n' => {
                out.push_str(&raw[chunk_start..i]);
                finish_line(&mut out);
                i += 1;
                chunk_start = i;
            }
            b'\r' => {
                out.push_str(&raw[chunk_start..i]);
                finish_line(&mut out);
                i += if i + 1 < len && bytes[i + 1] == b'\n' {
                    2
                } else {
                    1
                };
                chunk_start = i;
            }
            b'\\' if i + 1 < len => match bytes[i + 1] {
                b'N' | b'n' => {
                    out.push_str(&raw[chunk_start..i]);
                    finish_line(&mut out);
                    i += 2;
                    chunk_start = i;
                }
                b'h' => {
                    out.push_str(&raw[chunk_start..i]);
                    out.push(' ');
                    i += 2;
                    chunk_start = i;
                }
                _ => {
                    i += 1;
                }
            },
            b'{' => {
                if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'}') {
                    out.push_str(&raw[chunk_start..i]);
                    i += rel_end + 2;
                    chunk_start = i;
                } else {
                    i += 1;
                }
            }
            b'<' if i + 1 < len => {
                let next = bytes[i + 1];
                if next.is_ascii_alphabetic() || next == b'/' || next == b'!' {
                    if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'>') {
                        out.push_str(&raw[chunk_start..i]);
                        let inner = &raw[i + 1..i + 1 + rel_end];
                        let trimmed = inner.trim().trim_end_matches('/').trim();
                        if trimmed.eq_ignore_ascii_case("br") {
                            finish_line(&mut out);
                        }
                        i += rel_end + 2;
                        chunk_start = i;
                        continue;
                    }
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    if chunk_start < len {
        out.push_str(&raw[chunk_start..]);
    }
    finalize_lines(&mut out);
    out
}

/// Parse a Jellyfin `Stream.js` track-events document into sorted, normalised [`SubtitleCue`]s.
#[cfg(test)]
pub(crate) fn parse_track_events(json: &str) -> Result<Vec<SubtitleCue>, serde_json::Error> {
    let payload: TrackEventsPayload = serde_json::from_str(json)?;
    parse_payload(payload)
}

fn parse_payload(payload: TrackEventsPayload) -> Result<Vec<SubtitleCue>, serde_json::Error> {
    let mut cues = Vec::with_capacity(payload.track_events.len());
    for (idx, ev) in payload.track_events.into_iter().enumerate() {
        let start_secs = ticks_to_secs(ev.start_position_ticks);
        let end_secs = ticks_to_secs(ev.end_position_ticks);
        if !start_secs.is_finite() || !end_secs.is_finite() || end_secs <= start_secs {
            continue;
        }
        let text = normalize_cue_text(&ev.text);
        if text.is_empty() {
            continue;
        }
        let id = if ev.id.is_empty() {
            format!("cue-{idx}")
        } else {
            ev.id
        };
        cues.push(SubtitleCue {
            id,
            text,
            start_secs,
            end_secs,
        });
    }
    cues.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
    Ok(cues)
}

/// Sorted cues paired with prefix-maximum `end_secs` so range queries run in `O(log N + k)`
/// even when long signs/songs overlap shorter dialogue cues.
pub(crate) struct IndexedCues {
    cues: Vec<SubtitleCue>,
    prefix_max_end: Vec<f64>,
}

impl IndexedCues {
    pub(crate) fn from_sorted(cues: Vec<SubtitleCue>) -> Self {
        let mut prefix_max_end = Vec::with_capacity(cues.len());
        let mut max_end = f64::NEG_INFINITY;
        for cue in &cues {
            if cue.end_secs > max_end {
                max_end = cue.end_secs;
            }
            prefix_max_end.push(max_end);
        }
        Self {
            cues,
            prefix_max_end,
        }
    }

    /// Fill `out_indices` with the sorted indices of cues active at `query` (`pos - offset`)
    /// and return `valid_until`: the earliest cue-timeline timestamp (`> query`) at which the
    /// active set can change (`min(min active cue end_secs, next upcoming cue start_secs)`),
    /// or `f64::INFINITY` if no future boundary exists.
    pub(crate) fn fill_active_indices_and_next_boundary(
        &self,
        query: f64,
        out_indices: &mut Vec<usize>,
    ) -> f64 {
        out_indices.clear();
        if !query.is_finite() {
            return f64::INFINITY;
        }
        let upper = self.cues.partition_point(|cue| cue.start_secs <= query);
        let lower = self.prefix_max_end[..upper].partition_point(|&max_end| max_end <= query);
        let mut valid_until = self
            .cues
            .get(upper)
            .map_or(f64::INFINITY, |cue| cue.start_secs);
        for (rel_idx, cue) in self.cues[lower..upper].iter().enumerate() {
            if query < cue.end_secs {
                out_indices.push(lower + rel_idx);
                if cue.end_secs < valid_until {
                    valid_until = cue.end_secs;
                }
            }
        }
        valid_until
    }

    #[cfg(test)]
    pub(crate) fn active_at(&self, media_pos_secs: f64, offset_secs: f64) -> Vec<SubtitleCue> {
        if !media_pos_secs.is_finite() || !offset_secs.is_finite() {
            return Vec::new();
        }
        let query = media_pos_secs - offset_secs;
        let mut indices = Vec::new();
        let _ = self.fill_active_indices_and_next_boundary(query, &mut indices);
        indices
            .into_iter()
            .map(|idx| self.cues[idx].clone())
            .collect()
    }
}

/// Compute the precision timer delay (ms) until `next_change` at the current `playback_rate`.
/// Returns `None` when there is no finite upcoming boundary.
pub(crate) fn compute_next_boundary_delay_ms(
    query: f64,
    next_change: f64,
    playback_rate: f64,
) -> Option<u32> {
    if !query.is_finite() || !next_change.is_finite() {
        return None;
    }
    let rate = if playback_rate.is_finite() {
        playback_rate.max(0.1)
    } else {
        1.0
    };
    let delta_ms = ((next_change - query) / rate) * 1000.0;
    if !delta_ms.is_finite() {
        return None;
    }
    Some((delta_ms.ceil() + 2.0).clamp(MIN_BOUNDARY_DELAY_MS, MAX_BOUNDARY_DELAY_MS) as u32)
}

/// Select every cue active at `media_pos_secs - offset_secs` (§7.6).
/// Positive `offset_secs` displays subtitles later in playback.
/// Expects `cues` to be sorted by `start_secs`.
#[cfg(test)]
pub(crate) fn active_cues_at(
    cues: &[SubtitleCue],
    media_pos_secs: f64,
    offset_secs: f64,
) -> Vec<SubtitleCue> {
    if !media_pos_secs.is_finite() || !offset_secs.is_finite() {
        return Vec::new();
    }
    let query = media_pos_secs - offset_secs;
    let upper = cues.partition_point(|cue| cue.start_secs <= query);
    cues[..upper]
        .iter()
        .filter(|cue| query < cue.end_secs)
        .cloned()
        .collect()
}

/// Map a subtitle codec identifier to libbitsub's renderer selector (`"pgs"`, `"vobsub"`, `"dvb"`).
pub(crate) fn bitmap_format_for_codec(codec: Option<&str>) -> &'static str {
    match codec.unwrap_or("").to_ascii_lowercase().as_str() {
        "dvdsub" | "vobsub" | "dvd_subtitle" => "vobsub",
        "dvbsub" | "dvb_subtitle" => "dvb",
        _ => "pgs",
    }
}

/// Compute `(left, top, width, height)` in CSS pixels of the rendered video content box inside
/// a `<video>` element box according to [`AspectMode`].
pub(crate) fn compute_content_box(
    offset_left: f64,
    offset_top: f64,
    elem_w: f64,
    elem_h: f64,
    video_w: f64,
    video_h: f64,
    aspect: AspectMode,
) -> (f64, f64, f64, f64) {
    if elem_w <= 0.0 || elem_h <= 0.0 || video_w <= 0.0 || video_h <= 0.0 {
        return (offset_left, offset_top, elem_w.max(0.0), elem_h.max(0.0));
    }
    let (w, h) = match aspect {
        AspectMode::Fill => (elem_w, elem_h),
        AspectMode::Auto => {
            let video_ratio = video_w / video_h;
            let elem_ratio = elem_w / elem_h;
            if elem_ratio > video_ratio {
                (elem_h * video_ratio, elem_h)
            } else {
                (elem_w, elem_w / video_ratio)
            }
        }
        AspectMode::Cover => {
            let video_ratio = video_w / video_h;
            let elem_ratio = elem_w / elem_h;
            if elem_ratio > video_ratio {
                (elem_w, elem_w / video_ratio)
            } else {
                (elem_h * video_ratio, elem_h)
            }
        }
    };
    (
        offset_left + (elem_w - w) / 2.0,
        offset_top + (elem_h - h) / 2.0,
        w,
        h,
    )
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn replace_canvas_if_same(
    slot: &mut HtmlCanvasElement,
    expected: &HtmlCanvasElement,
    fresh: Option<HtmlCanvasElement>,
) {
    if slot.is_same_node(Some(expected.as_ref())) {
        if let Some(c) = fresh {
            *slot = c;
        }
    } else if let Some(c) = fresh {
        c.remove();
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn ensure_ios_text_track(video: &HtmlVideoElement, track: &PlayerSubtitleTrack) {
    if let Some(vtt_url) = track.vtt_url.as_deref() {
        let showing = bridge::is_webkit_displaying_fullscreen(video);
        bridge::set_ios_text_track(
            video,
            vtt_url,
            &track.display_title,
            track.language.as_deref().unwrap_or(""),
            showing,
        );
    }
}

#[cfg(target_arch = "wasm32")]
enum ActivePrimary {
    None,
    Text(i32),
    Ass {
        handle: JsValue,
        canvas: HtmlCanvasElement,
    },
    Bitmap {
        handle: JsValue,
        canvas: HtmlCanvasElement,
        _on_loaded: Closure<dyn FnMut()>,
        _on_error: Closure<dyn FnMut(String)>,
    },
}

#[cfg(target_arch = "wasm32")]
struct TrackWindowState {
    track_index: Option<i32>,
    valid_from: f64,
    valid_until: f64,
    active_indices: Vec<usize>,
    scratch_indices: Vec<usize>,
}

#[cfg(target_arch = "wasm32")]
impl Default for TrackWindowState {
    fn default() -> Self {
        Self {
            track_index: None,
            valid_from: f64::INFINITY,
            valid_until: f64::NEG_INFINITY,
            active_indices: Vec::new(),
            scratch_indices: Vec::new(),
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl TrackWindowState {
    fn reset(&mut self) {
        self.track_index = None;
        self.valid_from = f64::INFINITY;
        self.valid_until = f64::NEG_INFINITY;
        self.active_indices.clear();
    }

    #[inline]
    fn covers(&self, track_index: Option<i32>, query: f64) -> bool {
        match track_index {
            None => self.track_index.is_none(),
            Some(idx) => {
                self.track_index == Some(idx)
                    && query >= self.valid_from
                    && query < self.valid_until
            }
        }
    }

    /// Evaluate the active cues for `track_index` at cue-timeline `query`.
    /// Returns `valid_until` (next boundary timestamp in cue-timeline seconds, or `f64::INFINITY`).
    fn evaluate(
        &mut self,
        cache: &HashMap<i32, IndexedCues>,
        track_index: Option<i32>,
        query: f64,
        signal: RwSignal<Vec<SubtitleCue>>,
    ) -> f64 {
        let Some(idx) = track_index else {
            if self.track_index.is_some() || !self.active_indices.is_empty() {
                self.reset();
            }
            if signal.try_with_untracked(|cur| !cur.is_empty()) == Some(true) {
                let _ = signal.try_set(Vec::new());
            }
            return f64::INFINITY;
        };

        // O(1) invariant window hit: 0 binary searches, 0 allocations, 0 signal writes.
        if self.track_index == Some(idx) && query >= self.valid_from && query < self.valid_until {
            return self.valid_until;
        }

        let Some(indexed) = cache.get(&idx) else {
            self.reset();
            if signal.try_with_untracked(|cur| !cur.is_empty()) == Some(true) {
                let _ = signal.try_set(Vec::new());
            }
            return f64::INFINITY;
        };

        let valid_until =
            indexed.fill_active_indices_and_next_boundary(query, &mut self.scratch_indices);
        let track_changed = self.track_index != Some(idx);
        let indices_changed = self.active_indices != self.scratch_indices;

        if track_changed || indices_changed {
            let was_empty = self.active_indices.is_empty();
            std::mem::swap(&mut self.active_indices, &mut self.scratch_indices);
            let now_empty = self.active_indices.is_empty();
            if !(was_empty && now_empty) {
                let next_cues: Vec<SubtitleCue> = self
                    .active_indices
                    .iter()
                    .map(|&i| indexed.cues[i].clone())
                    .collect();
                if signal.try_with_untracked(|cur| cur != &next_cues) == Some(true) {
                    let _ = signal.try_set(next_cues);
                }
            }
        }

        self.track_index = Some(idx);
        if query.is_finite() {
            self.valid_from = query;
            self.valid_until = valid_until;
        } else {
            self.valid_from = f64::INFINITY;
            self.valid_until = f64::NEG_INFINITY;
        }
        valid_until
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct SubtitleManager {
    cache: HashMap<i32, IndexedCues>,
    handle: String,
    primary_gen: u64,
    secondary_gen: u64,
    primary: ActivePrimary,
    secondary: Option<i32>,
    primary_window: TrackWindowState,
    secondary_window: TrackWindowState,
    boundary_timer: Option<Timeout>,
}

#[cfg(target_arch = "wasm32")]
impl Default for SubtitleManager {
    fn default() -> Self {
        Self {
            cache: HashMap::new(),
            handle: String::new(),
            primary_gen: 0,
            secondary_gen: 0,
            primary: ActivePrimary::None,
            secondary: None,
            primary_window: TrackWindowState::default(),
            secondary_window: TrackWindowState::default(),
            boundary_timer: None,
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl SubtitleManager {
    pub(crate) fn set_session_handle(&mut self, handle: &str) {
        if self.handle != handle {
            self.cache.clear();
            self.primary_window.reset();
            self.secondary_window.reset();
            self.boundary_timer = None;
            self.handle = handle.to_string();
        }
    }

    pub(crate) fn next_primary_gen(&mut self) -> u64 {
        self.primary_gen = self.primary_gen.wrapping_add(1);
        self.primary_gen
    }

    pub(crate) fn has_text_tracks(&self) -> bool {
        matches!(self.primary, ActivePrimary::Text(_)) || self.secondary.is_some()
    }

    fn primary_text_index(&self) -> Option<i32> {
        match self.primary {
            ActivePrimary::Text(idx) => Some(idx),
            _ => None,
        }
    }

    pub(crate) fn stop_timer(&mut self) {
        self.boundary_timer = None;
    }

    pub(crate) fn clear_primary(&mut self, ctrl: PlayerController, dom: Option<&mut PlayerDom>) {
        self.primary_gen = self.primary_gen.wrapping_add(1);
        self.primary_window.reset();
        let prev = std::mem::replace(&mut self.primary, ActivePrimary::None);
        match prev {
            ActivePrimary::Ass { handle, canvas } => {
                let fresh = bridge::destroy_jassub(&handle);
                if let Some(dom) = dom {
                    replace_canvas_if_same(&mut dom.ass_canvas, &canvas, fresh);
                } else if let Some(c) = fresh {
                    c.remove();
                }
            }
            ActivePrimary::Bitmap { handle, canvas, .. } => {
                let fresh = bridge::destroy_bitmap_subtitle(&handle);
                if let Some(dom) = dom {
                    replace_canvas_if_same(&mut dom.bitmap_canvas, &canvas, fresh);
                } else if let Some(c) = fresh {
                    c.remove();
                }
            }
            ActivePrimary::None | ActivePrimary::Text(_) => {}
        }
        if ctrl.active_cues.try_with_untracked(|c| !c.is_empty()) == Some(true) {
            let _ = ctrl.active_cues.try_set(Vec::new());
        }
        if self.secondary.is_none() {
            self.boundary_timer = None;
        }
    }

    pub(crate) fn clear_secondary(&mut self, ctrl: PlayerController) {
        self.secondary_gen = self.secondary_gen.wrapping_add(1);
        self.secondary = None;
        self.secondary_window.reset();
        if ctrl.secondary_cues.try_with_untracked(|c| !c.is_empty()) == Some(true) {
            let _ = ctrl.secondary_cues.try_set(Vec::new());
        }
        if !matches!(self.primary, ActivePrimary::Text(_)) {
            self.boundary_timer = None;
        }
    }

    pub(crate) fn clear_all(&mut self, ctrl: PlayerController, mut dom: Option<&mut PlayerDom>) {
        if let Some(dom_ref) = dom.as_deref() {
            bridge::clear_ios_text_tracks(&dom_ref.video);
        }
        self.clear_primary(ctrl, dom.take());
        self.clear_secondary(ctrl);
        self.boundary_timer = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn activate_primary(
        &mut self,
        instance_id: u64,
        op_gen: u64,
        ctrl: PlayerController,
        dom: &mut PlayerDom,
        track: Option<&PlayerSubtitleTrack>,
        fonts: &[String],
        is_ios: bool,
        offset_secs: f64,
        pos_secs: f64,
        playback_rate: f64,
        is_playing_and_visible: bool,
    ) {
        bridge::clear_ios_text_tracks(&dom.video);
        self.clear_primary(ctrl, Some(dom));

        let Some(track) = track else {
            return;
        };

        if is_ios
            && matches!(
                track.renderer,
                SubtitleRenderer::Text | SubtitleRenderer::Ass
            )
        {
            ensure_ios_text_track(&dom.video, track);
        }

        match track.renderer {
            SubtitleRenderer::Text => {
                self.activate_text_primary(
                    instance_id,
                    op_gen,
                    ctrl,
                    track,
                    pos_secs,
                    playback_rate,
                    is_playing_and_visible,
                );
            }
            SubtitleRenderer::Ass => {
                let Some(source_url) = track.source_url.clone() else {
                    self.activate_text_primary(
                        instance_id,
                        op_gen,
                        ctrl,
                        track,
                        pos_secs,
                        playback_rate,
                        is_playing_and_visible,
                    );
                    return;
                };
                let sub_gen = self.next_primary_gen();
                let video = dom.video.clone();
                let canvas = bridge::replace_canvas(&dom.ass_canvas)
                    .unwrap_or_else(|| dom.ass_canvas.clone());
                dom.ass_canvas = canvas.clone();
                let fonts_json = serde_json::to_string(fonts).unwrap_or_else(|_| "[]".to_string());
                let fallback_track = track.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let is_current = Closure::<dyn FnMut() -> bool>::new(move || {
                        super::engine::is_primary_sub_gen_current(instance_id, op_gen, sub_gen)
                    });
                    // Positive subtitle_offset_secs delays subtitles; jassub adds timeOffset to
                    // mediaTime, so pass the negated offset.
                    let res = wasm_bindgen_futures::JsFuture::from(bridge::create_jassub(
                        &video,
                        &canvas,
                        &source_url,
                        &fonts_json,
                        -offset_secs,
                        is_current.as_ref().unchecked_ref(),
                    ))
                    .await;
                    drop(is_current);
                    match res {
                        Ok(handle) if !handle.is_null() && !handle.is_undefined() => {
                            let new_canvas = bridge::jassub_canvas(&handle);
                            super::engine::on_jassub_ready(
                                instance_id,
                                op_gen,
                                sub_gen,
                                handle,
                                canvas,
                                new_canvas,
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            let replacement = bridge::extract_replacement_canvas(&err);
                            web_sys::console::warn_2(
                                &JsValue::from_str("[mchub-player] jassub failed to initialize:"),
                                &err,
                            );
                            super::engine::on_jassub_failed(
                                instance_id,
                                op_gen,
                                sub_gen,
                                canvas,
                                replacement,
                                fallback_track,
                            );
                        }
                    }
                });
            }
            SubtitleRenderer::Bitmap => {
                let sub_gen = self.next_primary_gen();
                let track_index = track.index;
                let Some(source_url) = track.source_url.clone() else {
                    wasm_bindgen_futures::spawn_local(async move {
                        super::engine::on_bitmap_failed(instance_id, op_gen, sub_gen, track_index);
                    });
                    return;
                };
                let format = bitmap_format_for_codec(track.codec.as_deref());
                let video = dom.video.clone();
                let canvas = bridge::replace_canvas(&dom.bitmap_canvas)
                    .unwrap_or_else(|| dom.bitmap_canvas.clone());
                dom.bitmap_canvas = canvas.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let is_current = Closure::<dyn FnMut() -> bool>::new(move || {
                        super::engine::is_primary_sub_gen_current(instance_id, op_gen, sub_gen)
                    });
                    let on_loaded = Closure::<dyn FnMut()>::new(|| {});
                    let on_error = Closure::<dyn FnMut(String)>::new(move |msg: String| {
                        web_sys::console::warn_1(&JsValue::from_str(&format!(
                            "[mchub-player] libbitsub error on track {track_index}, falling back to burn-in: {msg}"
                        )));
                        super::engine::on_bitmap_failed(instance_id, op_gen, sub_gen, track_index);
                    });
                    let res = wasm_bindgen_futures::JsFuture::from(bridge::create_bitmap_subtitle(
                        format,
                        &video,
                        &canvas,
                        &source_url,
                        -offset_secs,
                        is_current.as_ref().unchecked_ref(),
                        on_loaded.as_ref().unchecked_ref(),
                        on_error.as_ref().unchecked_ref(),
                    ))
                    .await;
                    drop(is_current);
                    match res {
                        Ok(handle) if !handle.is_null() && !handle.is_undefined() => {
                            super::engine::on_bitmap_ready(
                                instance_id,
                                op_gen,
                                sub_gen,
                                handle,
                                canvas,
                                on_loaded,
                                on_error,
                            );
                        }
                        Ok(_) => {}
                        Err(err) => {
                            web_sys::console::warn_2(
                                &JsValue::from_str(
                                    "[mchub-player] libbitsub failed to initialize:",
                                ),
                                &err,
                            );
                            super::engine::on_bitmap_failed(
                                instance_id,
                                op_gen,
                                sub_gen,
                                track_index,
                            );
                        }
                    }
                });
            }
            SubtitleRenderer::BurnIn | SubtitleRenderer::Unsupported => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn activate_text_primary(
        &mut self,
        instance_id: u64,
        op_gen: u64,
        ctrl: PlayerController,
        track: &PlayerSubtitleTrack,
        pos_secs: f64,
        playback_rate: f64,
        is_playing_and_visible: bool,
    ) {
        let Some(url) = track.events_url.clone() else {
            return;
        };
        let sub_gen = self.next_primary_gen();
        self.primary = ActivePrimary::Text(track.index);
        self.primary_window.reset();

        if self.cache.contains_key(&track.index) {
            self.sync_text_cues_and_schedule(
                instance_id,
                ctrl,
                pos_secs,
                playback_rate,
                is_playing_and_visible,
            );
            return;
        }
        let handle = self.handle.clone();
        let index = track.index;
        wasm_bindgen_futures::spawn_local(async move {
            match api::api_get::<TrackEventsPayload>(&url).await {
                Ok(payload) => {
                    if let Ok(cues) = parse_payload(payload) {
                        super::engine::on_text_cues_loaded(
                            instance_id,
                            op_gen,
                            sub_gen,
                            true,
                            handle,
                            index,
                            cues,
                        );
                    }
                }
                Err(err) if err.status == 404 && err.code == "handle_expired" => {
                    super::engine::on_handle_expired(instance_id, op_gen, &handle);
                }
                Err(err) => {
                    web_sys::console::warn_1(&JsValue::from_str(&format!(
                        "[mchub-player] failed to load subtitle track {index}: {}",
                        err.message
                    )));
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn activate_secondary(
        &mut self,
        instance_id: u64,
        op_gen: u64,
        ctrl: PlayerController,
        track: Option<&PlayerSubtitleTrack>,
        pos_secs: f64,
        playback_rate: f64,
        is_playing_and_visible: bool,
    ) {
        self.clear_secondary(ctrl);
        let Some(track) = track else {
            return;
        };
        if track.renderer != SubtitleRenderer::Text {
            return;
        }
        let Some(url) = track.events_url.clone() else {
            return;
        };
        self.secondary_gen = self.secondary_gen.wrapping_add(1);
        let sub_gen = self.secondary_gen;
        self.secondary = Some(track.index);
        self.secondary_window.reset();

        if self.cache.contains_key(&track.index) {
            self.sync_text_cues_and_schedule(
                instance_id,
                ctrl,
                pos_secs,
                playback_rate,
                is_playing_and_visible,
            );
            return;
        }
        let handle = self.handle.clone();
        let index = track.index;
        wasm_bindgen_futures::spawn_local(async move {
            match api::api_get::<TrackEventsPayload>(&url).await {
                Ok(payload) => {
                    if let Ok(cues) = parse_payload(payload) {
                        super::engine::on_text_cues_loaded(
                            instance_id,
                            op_gen,
                            sub_gen,
                            false,
                            handle,
                            index,
                            cues,
                        );
                    }
                }
                Err(err) if err.status == 404 && err.code == "handle_expired" => {
                    super::engine::on_handle_expired(instance_id, op_gen, &handle);
                }
                Err(_) => {}
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_text_load(
        &mut self,
        instance_id: u64,
        sub_gen: u64,
        is_primary: bool,
        handle: String,
        index: i32,
        cues: Vec<SubtitleCue>,
        ctrl: PlayerController,
        pos_secs: f64,
        playback_rate: f64,
        is_playing_and_visible: bool,
    ) {
        if self.handle != handle {
            return;
        }
        self.cache.insert(index, IndexedCues::from_sorted(cues));
        let matches_gen = if is_primary {
            self.primary_window.reset();
            self.primary_gen == sub_gen
        } else {
            self.secondary_window.reset();
            self.secondary_gen == sub_gen
        };
        if matches_gen {
            self.sync_text_cues_and_schedule(
                instance_id,
                ctrl,
                pos_secs,
                playback_rate,
                is_playing_and_visible,
            );
        }
    }

    pub(crate) fn finish_jassub_ready(
        &mut self,
        sub_gen: u64,
        handle: JsValue,
        owner_canvas: HtmlCanvasElement,
        dom: Option<&mut PlayerDom>,
        aspect: AspectMode,
    ) {
        if self.primary_gen != sub_gen {
            let fresh = bridge::destroy_jassub(&handle);
            if let Some(dom) = dom {
                replace_canvas_if_same(&mut dom.ass_canvas, &owner_canvas, fresh);
            } else if let Some(c) = fresh {
                c.remove();
            }
            return;
        }
        if let Some(dom) = dom {
            dom.ass_canvas = owner_canvas.clone();
            apply_canvas_box(&dom.video, &dom.ass_canvas, aspect, Some((&handle, true)));
        }
        self.primary = ActivePrimary::Ass {
            handle,
            canvas: owner_canvas,
        };
    }

    pub(crate) fn is_primary_gen(&self, sub_gen: u64) -> bool {
        self.primary_gen == sub_gen
    }

    pub(crate) fn finish_bitmap_ready(
        &mut self,
        sub_gen: u64,
        handle: JsValue,
        owner_canvas: HtmlCanvasElement,
        on_loaded: Closure<dyn FnMut()>,
        on_error: Closure<dyn FnMut(String)>,
        dom: Option<&mut PlayerDom>,
    ) {
        if self.primary_gen != sub_gen {
            let fresh = bridge::destroy_bitmap_subtitle(&handle);
            if let Some(dom) = dom {
                replace_canvas_if_same(&mut dom.bitmap_canvas, &owner_canvas, fresh);
            } else if let Some(c) = fresh {
                c.remove();
            }
            return;
        }
        self.primary = ActivePrimary::Bitmap {
            handle,
            canvas: owner_canvas,
            _on_loaded: on_loaded,
            _on_error: on_error,
        };
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_offset(
        &mut self,
        instance_id: u64,
        ctrl: PlayerController,
        pos_secs: f64,
        offset_secs: f64,
        playback_rate: f64,
        is_playing_and_visible: bool,
    ) {
        match &self.primary {
            ActivePrimary::Ass { handle, .. } => {
                bridge::set_jassub_time_offset(handle, -offset_secs);
            }
            ActivePrimary::Bitmap { handle, .. } => {
                bridge::set_bitmap_time_offset(handle, -offset_secs);
            }
            ActivePrimary::Text(_) | ActivePrimary::None => {}
        }
        self.sync_text_cues_and_schedule(
            instance_id,
            ctrl,
            pos_secs,
            playback_rate,
            is_playing_and_visible,
        );
    }

    pub(crate) fn resize(&self, dom: &PlayerDom, aspect: AspectMode, force_repaint: bool) {
        if let ActivePrimary::Ass { handle, canvas } = &self.primary {
            apply_canvas_box(&dom.video, canvas, aspect, Some((handle, force_repaint)));
        }
    }

    /// Cheap O(1) drift/stall safety net invoked from `on_time_update`.
    /// When `query` stays inside both invariant active-cue windows and the boundary timer is
    /// already armed (or no finite boundary exists), this returns immediately with 0 allocations.
    pub(crate) fn on_time_update_tick(
        &mut self,
        instance_id: u64,
        ctrl: PlayerController,
        pos_secs: f64,
        playback_rate: f64,
        is_playing_and_visible: bool,
    ) {
        if !self.has_text_tracks() {
            return;
        }
        let offset = ctrl.subtitle_offset_secs.try_get_untracked().unwrap_or(0.0);
        let query = pos_secs - offset;
        let primary_idx = self.primary_text_index();
        let secondary_idx = self.secondary;

        if self.primary_window.covers(primary_idx, query)
            && self.secondary_window.covers(secondary_idx, query)
        {
            if !is_playing_and_visible {
                self.boundary_timer = None;
                return;
            }
            let next_change = self
                .primary_window
                .valid_until
                .min(self.secondary_window.valid_until);
            if self.boundary_timer.is_some() || !next_change.is_finite() {
                return;
            }
        }

        self.sync_text_cues_and_schedule(
            instance_id,
            ctrl,
            pos_secs,
            playback_rate,
            is_playing_and_visible,
        );
    }

    /// Evaluate active primary + secondary text cues (using the invariant window fast path when
    /// valid) and schedule a single precision `Timeout` for the exact next cue boundary.
    pub(crate) fn sync_text_cues_and_schedule(
        &mut self,
        instance_id: u64,
        ctrl: PlayerController,
        pos_secs: f64,
        playback_rate: f64,
        is_playing_and_visible: bool,
    ) {
        if !self.has_text_tracks() {
            self.boundary_timer = None;
            return;
        }
        let offset = ctrl.subtitle_offset_secs.try_get_untracked().unwrap_or(0.0);
        let query = pos_secs - offset;
        let primary_idx = self.primary_text_index();
        let secondary_idx = self.secondary;

        let next_primary =
            self.primary_window
                .evaluate(&self.cache, primary_idx, query, ctrl.active_cues);
        let next_secondary =
            self.secondary_window
                .evaluate(&self.cache, secondary_idx, query, ctrl.secondary_cues);
        let next_change = next_primary.min(next_secondary);

        if !is_playing_and_visible {
            self.boundary_timer = None;
            return;
        }

        match compute_next_boundary_delay_ms(query, next_change, playback_rate) {
            Some(delay_ms) => {
                self.boundary_timer = Some(Timeout::new(delay_ms, move || {
                    super::engine::on_subtitle_boundary_timer(instance_id, ctrl);
                }));
            }
            None => {
                self.boundary_timer = None;
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn apply_canvas_box(
    video: &HtmlVideoElement,
    canvas: &HtmlCanvasElement,
    aspect: AspectMode,
    jassub: Option<(&JsValue, bool)>,
) {
    let elem_w = f64::from(video.client_width());
    let elem_h = f64::from(video.client_height());
    let video_w = f64::from(video.video_width());
    let video_h = f64::from(video.video_height());
    let offset_left = f64::from(video.offset_left());
    let offset_top = f64::from(video.offset_top());
    let (left, top, width, height) = compute_content_box(
        offset_left,
        offset_top,
        elem_w,
        elem_h,
        video_w,
        video_h,
        aspect,
    );
    if let Some((handle, force_repaint)) = jassub {
        // `resizeJassub` applies deduplicated CSSOM positioning and worker resizing;
        // `.mh-player-ass` already sets `position: absolute; pointer-events: none` in CSS.
        bridge::resize_jassub(handle, force_repaint, left, top, width, height);
    } else if width > 0.0 && height > 0.0 {
        let style = web_sys::HtmlElement::style(canvas);
        let _ = style.set_property("left", &format!("{left}px"));
        let _ = style.set_property("top", &format!("{top}px"));
        let _ = style.set_property("width", &format!("{}px", width.round()));
        let _ = style.set_property("height", &format!("{}px", height.round()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ass_overrides_html_tags_and_line_breaks() {
        assert_eq!(
            normalize_cue_text(r"{\an8\pos(320,40)}<i>Hello</i>\N<b>world</b>!"),
            "Hello\nworld!"
        );
        assert_eq!(
            normalize_cue_text("Line 1<br/>Line 2<BR>Line\\h3\\nLine 4"),
            "Line 1\nLine 2\nLine 3\nLine 4"
        );
        assert_eq!(
            normalize_cue_text("<font color=\"#ffff00\">Keep x < y > z</font>"),
            "Keep x < y > z"
        );
        assert_eq!(
            normalize_cue_text("Unclosed {brace stays"),
            "Unclosed {brace stays"
        );
        assert_eq!(normalize_cue_text("{\\i1}   {\\i0}"), "");
        // Fast path, multi-byte UTF-8, indentation, internal blank lines, CR/CRLF.
        assert_eq!(normalize_cue_text("Plain cue  "), "Plain cue");
        assert_eq!(
            normalize_cue_text("   \n  indented  \n   \n日本語  \n\t "),
            "  indented\n\n日本語"
        );
        assert_eq!(
            normalize_cue_text("Line 1\r\nLine 2\rLine 3  \r\n"),
            "Line 1\nLine 2\nLine 3"
        );
        assert_eq!(normalize_cue_text("a < b and c > d"), "a < b and c > d");
        assert_eq!(normalize_cue_text("<!-- comment -->Visible"), "Visible");
    }

    #[test]
    fn invariant_cue_window_and_boundary_delay() {
        let overlap = IndexedCues::from_sorted(vec![
            SubtitleCue {
                id: "sign".into(),
                text: "Title card".into(),
                start_secs: 1.0,
                end_secs: 20.0,
            },
            SubtitleCue {
                id: "d1".into(),
                text: "First".into(),
                start_secs: 2.0,
                end_secs: 4.0,
            },
            SubtitleCue {
                id: "d2".into(),
                text: "Second".into(),
                start_secs: 8.0,
                end_secs: 10.0,
            },
        ]);
        let mut idx = Vec::new();
        // Before first cue: empty, valid until 1.0
        assert_eq!(
            overlap.fill_active_indices_and_next_boundary(0.2, &mut idx),
            1.0
        );
        assert!(idx.is_empty());
        // Inside sign before d1: [0], valid until d1 start 2.0
        assert_eq!(
            overlap.fill_active_indices_and_next_boundary(1.5, &mut idx),
            2.0
        );
        assert_eq!(idx, vec![0]);
        // Inside sign + d1: [0, 1], valid until d1 end 4.0
        assert_eq!(
            overlap.fill_active_indices_and_next_boundary(2.5, &mut idx),
            4.0
        );
        assert_eq!(idx, vec![0, 1]);
        // Between d1 and d2: [0], valid until d2 start 8.0
        assert_eq!(
            overlap.fill_active_indices_and_next_boundary(5.0, &mut idx),
            8.0
        );
        assert_eq!(idx, vec![0]);
        // After d2, inside sign: [0], valid until sign end 20.0
        assert_eq!(
            overlap.fill_active_indices_and_next_boundary(12.0, &mut idx),
            20.0
        );
        assert_eq!(idx, vec![0]);
        // Past all cues: empty, valid_until = INFINITY
        assert!(overlap
            .fill_active_indices_and_next_boundary(25.0, &mut idx)
            .is_infinite());
        assert!(idx.is_empty());

        assert_eq!(compute_next_boundary_delay_ms(1.0, 2.0, 1.0), Some(1002));
        assert_eq!(compute_next_boundary_delay_ms(1.0, 2.0, 2.0), Some(502));
        assert_eq!(compute_next_boundary_delay_ms(1.0, 1.001, 1.0), Some(16));
        assert_eq!(
            compute_next_boundary_delay_ms(1.0, 200.0, 1.0),
            Some(60_000)
        );
        assert_eq!(
            compute_next_boundary_delay_ms(1.0, f64::INFINITY, 1.0),
            None
        );
    }

    #[test]
    fn parses_track_events_and_selects_with_offset() {
        let raw = r#"{
            "TrackEvents": [
                {"Id": "b", "Text": "Second", "StartPositionTicks": 50000000, "EndPositionTicks": 80000000},
                {"Id": "a", "Text": "{\\i1}First\\Nline{\\i0}", "StartPositionTicks": 10000000, "EndPositionTicks": 30000000},
                {"Id": "empty", "Text": "{\\b1}{\\b0}", "StartPositionTicks": 0, "EndPositionTicks": 10000000},
                {"Id": "bad", "Text": "Zero len", "StartPositionTicks": 40000000, "EndPositionTicks": 40000000}
            ]
        }"#;
        let cues = parse_track_events(raw).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].id, "a");
        assert_eq!(cues[0].text, "First\nline");
        assert_eq!(active_cues_at(&cues, 0.9, 0.0).len(), 0);
        assert_eq!(active_cues_at(&cues, 1.0, 0.0)[0].id, "a");
        assert_eq!(active_cues_at(&cues, 3.0, 0.0).len(), 0);
        // +2.0s offset delays the 1..3s cue so it appears at 3..5s media time.
        assert_eq!(active_cues_at(&cues, 2.5, 2.0).len(), 0);
        assert_eq!(active_cues_at(&cues, 3.5, 2.0)[0].id, "a");
        // -0.5s offset advances the 1..3s cue so it appears at 0.5..2.5s.
        assert_eq!(active_cues_at(&cues, 0.6, -0.5)[0].id, "a");

        // Indexed lookup handles long overlapping cues alongside shorter ones.
        let overlap = IndexedCues::from_sorted(vec![
            SubtitleCue {
                id: "sign".into(),
                text: "Title card".into(),
                start_secs: 1.0,
                end_secs: 20.0,
            },
            SubtitleCue {
                id: "d1".into(),
                text: "First".into(),
                start_secs: 2.0,
                end_secs: 4.0,
            },
            SubtitleCue {
                id: "d2".into(),
                text: "Second".into(),
                start_secs: 8.0,
                end_secs: 10.0,
            },
            SubtitleCue {
                id: "later".into(),
                text: "Later".into(),
                start_secs: 25.0,
                end_secs: 27.0,
            },
        ]);
        let at_9: Vec<String> = overlap
            .active_at(9.0, 0.0)
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(at_9, vec!["sign", "d2"]);
        let at_15: Vec<String> = overlap
            .active_at(15.0, 0.0)
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(at_15, vec!["sign"]);
        assert!(overlap.active_at(21.0, 0.0).is_empty());
        assert_eq!(overlap.active_at(25.0, 0.0)[0].id, "later");
    }

    #[test]
    fn content_box_matches_aspect_modes() {
        // 16:9 video in 1000x1000 element
        let (l, t, w, h) =
            compute_content_box(0.0, 0.0, 1000.0, 1000.0, 1600.0, 900.0, AspectMode::Auto);
        assert!((l - 0.0).abs() < 0.01);
        assert!((w - 1000.0).abs() < 0.01);
        assert!((h - 562.5).abs() < 0.01);
        assert!((t - 218.75).abs() < 0.01);

        let (l, t, w, h) =
            compute_content_box(0.0, 0.0, 1000.0, 1000.0, 1600.0, 900.0, AspectMode::Fill);
        assert_eq!((l, t, w, h), (0.0, 0.0, 1000.0, 1000.0));

        let (l, t, w, h) =
            compute_content_box(0.0, 0.0, 1000.0, 1000.0, 1600.0, 900.0, AspectMode::Cover);
        assert!((t - 0.0).abs() < 0.01);
        assert!((h - 1000.0).abs() < 0.01);
        assert!(w > 1777.0 && l < -388.0);
    }
}
