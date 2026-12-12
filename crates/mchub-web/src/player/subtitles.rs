//! Subtitle loading, normalisation, cue scheduling, jassub (ASS), libbitsub (bitmap), and iOS
//! native-fullscreen `<track>` handling (§7.6).

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
#[cfg(target_arch = "wasm32")]
use std::collections::HashMap;
#[cfg(target_arch = "wasm32")]
use std::rc::Rc;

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

#[cfg(target_arch = "wasm32")]
const CUE_RAF_INTERVAL_MS: f64 = 100.0; // ~10 Hz (§7.6)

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

/// Normalise untrusted subtitle cue text to plain text with `\n` line breaks (§3.9, §7.6).
///
/// - Converts `\r\n`, `\r`, ASS `\N`, ASS `\n`, and HTML `<br>` / `<br/>` tags to `\n`.
/// - Converts ASS `\h` hard spaces to regular spaces.
/// - Strips ASS `{...}` override blocks (leaving unmatched `{` intact).
/// - Strips HTML-like tags (`<i>`, `</i>`, `<font ...>`, `<!-- ... -->`) while keeping ordinary
///   comparisons like `x < y > z` untouched.
pub(crate) fn normalize_cue_text(raw: &str) -> String {
    let unified = raw.replace("\r\n", "\n").replace('\r', "\n");
    let chars: Vec<char> = unified.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(unified.len());
    let mut i = 0;

    while i < len {
        let ch = chars[i];
        // ASS escape sequences: \N, \n, \h
        if ch == '\\' && i + 1 < len {
            match chars[i + 1] {
                'N' | 'n' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                'h' => {
                    out.push(' ');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        // ASS override tag block `{...}`
        if ch == '{' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '}') {
                i += rel_end + 2;
                continue;
            }
        }
        // HTML-like tag (`<tag...>`, `</tag>`, `<!...>`)
        if ch == '<' && i + 1 < len {
            let next = chars[i + 1];
            if next.is_ascii_alphabetic() || next == '/' || next == '!' {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '>') {
                    let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                    let trimmed = inner.trim().trim_end_matches('/').trim();
                    if trimmed.eq_ignore_ascii_case("br") {
                        out.push('\n');
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }

    let lines: Vec<&str> = out.split('\n').map(str::trim_end).collect();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    match (first, last) {
        (Some(start), Some(end)) => lines[start..=end].join("\n"),
        _ => String::new(),
    }
}

/// Parse a Jellyfin `Stream.js` track-events document into sorted, normalised [`SubtitleCue`]s.
#[cfg(test)]
pub(crate) fn parse_track_events(json: &str) -> Result<Vec<SubtitleCue>, serde_json::Error> {
    let payload: TrackEventsPayload = serde_json::from_str(json)?;
    parse_payload(payload)
}

fn parse_payload(payload: TrackEventsPayload) -> Result<Vec<SubtitleCue>, serde_json::Error> {
    let mut cues: Vec<SubtitleCue> = payload
        .track_events
        .into_iter()
        .enumerate()
        .filter_map(|(idx, ev)| {
            let start_secs = ticks_to_secs(ev.start_position_ticks);
            let end_secs = ticks_to_secs(ev.end_position_ticks);
            if !start_secs.is_finite() || !end_secs.is_finite() || end_secs <= start_secs {
                return None;
            }
            let text = normalize_cue_text(&ev.text);
            if text.is_empty() {
                return None;
            }
            let id = if ev.id.is_empty() {
                format!("cue-{idx}")
            } else {
                ev.id
            };
            Some(SubtitleCue {
                id,
                text,
                start_secs,
                end_secs,
            })
        })
        .collect();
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

    pub(crate) fn active_at(&self, media_pos_secs: f64, offset_secs: f64) -> Vec<SubtitleCue> {
        if !media_pos_secs.is_finite() || !offset_secs.is_finite() {
            return Vec::new();
        }
        let query = media_pos_secs - offset_secs;
        let upper = self.cues.partition_point(|cue| cue.start_secs <= query);
        let lower = self.prefix_max_end[..upper].partition_point(|&max_end| max_end <= query);
        self.cues[lower..upper]
            .iter()
            .filter(|cue| query < cue.end_secs)
            .cloned()
            .collect()
    }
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
type RafCallbackSlot = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

#[cfg(target_arch = "wasm32")]
struct RafLoop {
    raf_id: Rc<RefCell<Option<i32>>>,
    _callback: RafCallbackSlot,
}

#[cfg(target_arch = "wasm32")]
impl Drop for RafLoop {
    fn drop(&mut self) {
        if let Some(id) = self.raf_id.borrow_mut().take() {
            if let Some(window) = web_sys::window() {
                let _ = window.cancel_animation_frame(id);
            }
        }
        *self._callback.borrow_mut() = None;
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
    raf: Option<RafLoop>,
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
            raf: None,
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl SubtitleManager {
    pub(crate) fn set_session_handle(&mut self, handle: &str) {
        if self.handle != handle {
            self.cache.clear();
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

    pub(crate) fn stop_raf(&mut self) {
        self.raf = None;
    }

    pub(crate) fn start_raf_if_needed(&mut self, instance_id: u64, ctrl: PlayerController) {
        if self.has_text_tracks() {
            self.ensure_raf(instance_id, ctrl);
        }
    }

    pub(crate) fn clear_primary(&mut self, ctrl: PlayerController, dom: Option<&mut PlayerDom>) {
        self.primary_gen = self.primary_gen.wrapping_add(1);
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
        let _ = ctrl.active_cues.try_set(Vec::new());
        if self.secondary.is_none() {
            self.raf = None;
        }
    }

    pub(crate) fn clear_secondary(&mut self, ctrl: PlayerController) {
        self.secondary_gen = self.secondary_gen.wrapping_add(1);
        self.secondary = None;
        let _ = ctrl.secondary_cues.try_set(Vec::new());
        if !matches!(self.primary, ActivePrimary::Text(_)) {
            self.raf = None;
        }
    }

    pub(crate) fn clear_all(&mut self, ctrl: PlayerController, mut dom: Option<&mut PlayerDom>) {
        if let Some(dom_ref) = dom.as_deref() {
            bridge::clear_ios_text_tracks(&dom_ref.video);
        }
        self.clear_primary(ctrl, dom.take());
        self.clear_secondary(ctrl);
        self.raf = None;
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
        is_playing: bool,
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
                self.activate_text_primary(instance_id, op_gen, ctrl, track, is_playing);
            }
            SubtitleRenderer::Ass => {
                let Some(source_url) = track.source_url.clone() else {
                    self.activate_text_primary(instance_id, op_gen, ctrl, track, is_playing);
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

    pub(crate) fn activate_text_primary(
        &mut self,
        instance_id: u64,
        op_gen: u64,
        ctrl: PlayerController,
        track: &PlayerSubtitleTrack,
        is_playing: bool,
    ) {
        let Some(url) = track.events_url.clone() else {
            return;
        };
        let sub_gen = self.next_primary_gen();
        self.primary = ActivePrimary::Text(track.index);
        if is_playing {
            self.ensure_raf(instance_id, ctrl);
        }

        if self.cache.contains_key(&track.index) {
            self.refresh_text_cues(ctrl, ctrl.position_secs.try_get_untracked().unwrap_or(0.0));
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

    pub(crate) fn activate_secondary(
        &mut self,
        instance_id: u64,
        op_gen: u64,
        ctrl: PlayerController,
        track: Option<&PlayerSubtitleTrack>,
        is_playing: bool,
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
        if is_playing {
            self.ensure_raf(instance_id, ctrl);
        }

        if self.cache.contains_key(&track.index) {
            self.refresh_text_cues(ctrl, ctrl.position_secs.try_get_untracked().unwrap_or(0.0));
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
        sub_gen: u64,
        is_primary: bool,
        handle: String,
        index: i32,
        cues: Vec<SubtitleCue>,
        ctrl: PlayerController,
        pos_secs: f64,
    ) {
        if self.handle != handle {
            return;
        }
        self.cache.insert(index, IndexedCues::from_sorted(cues));
        let matches_gen = if is_primary {
            self.primary_gen == sub_gen
        } else {
            self.secondary_gen == sub_gen
        };
        if matches_gen {
            self.refresh_text_cues(ctrl, pos_secs);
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

    pub(crate) fn set_offset(&self, ctrl: PlayerController, pos_secs: f64, offset_secs: f64) {
        match &self.primary {
            ActivePrimary::Ass { handle, .. } => {
                bridge::set_jassub_time_offset(handle, -offset_secs);
            }
            ActivePrimary::Bitmap { handle, .. } => {
                bridge::set_bitmap_time_offset(handle, -offset_secs);
            }
            ActivePrimary::Text(_) | ActivePrimary::None => {}
        }
        self.refresh_text_cues(ctrl, pos_secs);
    }

    pub(crate) fn resize(&self, dom: &PlayerDom, aspect: AspectMode, force_repaint: bool) {
        if let ActivePrimary::Ass { handle, canvas } = &self.primary {
            apply_canvas_box(&dom.video, canvas, aspect, Some((handle, force_repaint)));
        }
    }

    pub(crate) fn refresh_text_cues(&self, ctrl: PlayerController, pos_secs: f64) {
        let offset = ctrl.subtitle_offset_secs.try_get_untracked().unwrap_or(0.0);
        let next_primary = match self.primary {
            ActivePrimary::Text(idx) => self
                .cache
                .get(&idx)
                .map(|cues| cues.active_at(pos_secs, offset))
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        if ctrl
            .active_cues
            .try_with_untracked(|cur| cur != &next_primary)
            == Some(true)
        {
            let _ = ctrl.active_cues.try_set(next_primary);
        }

        let next_secondary = match self.secondary {
            Some(idx) => self
                .cache
                .get(&idx)
                .map(|cues| cues.active_at(pos_secs, offset))
                .unwrap_or_default(),
            None => Vec::new(),
        };
        if ctrl
            .secondary_cues
            .try_with_untracked(|cur| cur != &next_secondary)
            == Some(true)
        {
            let _ = ctrl.secondary_cues.try_set(next_secondary);
        }
    }

    fn ensure_raf(&mut self, instance_id: u64, ctrl: PlayerController) {
        if self.raf.is_some() {
            return;
        }
        let Some(window) = web_sys::window() else {
            return;
        };
        let raf_id = Rc::new(RefCell::new(None::<i32>));
        let cb_slot: RafCallbackSlot = Rc::new(RefCell::new(None));
        let last_tick = Rc::new(RefCell::new(0.0f64));

        let raf_id_inner = Rc::clone(&raf_id);
        let cb_slot_inner = Rc::clone(&cb_slot);
        let closure = Closure::<dyn FnMut(f64)>::new(move |ts: f64| {
            *raf_id_inner.borrow_mut() = None;
            let should_refresh = {
                let mut last = last_tick.borrow_mut();
                if *last == 0.0 || ts - *last >= CUE_RAF_INTERVAL_MS {
                    *last = ts;
                    true
                } else {
                    false
                }
            };
            if !super::engine::refresh_subtitles_from_raf(instance_id, ctrl, should_refresh) {
                return;
            }
            if let Some(win) = web_sys::window() {
                if let Some(cb) = cb_slot_inner.borrow().as_ref() {
                    if let Ok(id) = win.request_animation_frame(cb.as_ref().unchecked_ref()) {
                        *raf_id_inner.borrow_mut() = Some(id);
                    }
                }
            }
        });
        if let Ok(id) = window.request_animation_frame(closure.as_ref().unchecked_ref()) {
            *raf_id.borrow_mut() = Some(id);
            *cb_slot.borrow_mut() = Some(closure);
            self.raf = Some(RafLoop {
                raf_id,
                _callback: cb_slot,
            });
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
    let style = web_sys::HtmlElement::style(canvas);
    if width > 0.0 && height > 0.0 {
        let _ = style.set_property("position", "absolute");
        let _ = style.set_property("pointer-events", "none");
        let _ = style.set_property("left", &format!("{left}px"));
        let _ = style.set_property("top", &format!("{top}px"));
        let _ = style.set_property("width", &format!("{}px", width.round()));
        let _ = style.set_property("height", &format!("{}px", height.round()));
    }
    if let Some((handle, force_repaint)) = jassub {
        bridge::resize_jassub(handle, force_repaint, left, top, width, height);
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
