//! Synced and plain lyrics panel inside Now Playing.
//!
//! Pure timing engine, instrumental-gap synthesis, auto-scroll yield/resume state machine,
//! and lyric-range Chat sharing live here with unit tests.

use gloo_timers::callback::Interval;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{music_chat_media_id, MediaKind, MediaRef, MusicLyrics, MusicTrack};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{copy_to_clipboard, encode_uri_component, get_json_cancellable, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::music::state::MusicUiContext;

/// Minimum silent gap (ms) before, between, or after synced lyric lines that renders an
/// instrumental interlude indicator.
pub const INSTRUMENTAL_GAP_MIN_MS: u64 = 5_000;

/// Milliseconds after the user's last manual scroll before auto-scroll resumes automatically.
pub const AUTO_SCROLL_RESUME_MS: u64 = 4_500;

/// Maximum consecutive lyric lines selectable for sharing to Chat.
pub const MAX_SHARE_LYRIC_LINES: usize = 5;

/// Character cap for the quoted lyric excerpt when sharing to Chat.
pub const MAX_SHARE_LYRIC_CHARS: usize = 420;

/// Guard window (ms) after programmatic scrolling so our own scroll offset changes never
/// falsely register as user scrolling.
const PROGRAMMATIC_SCROLL_GUARD_MS: f64 = 350.0;

/// Normalized timeline entry rendered in the lyrics view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LyricSegment {
    Line {
        /// Zero-based index among vocal lyric lines (used for share range selection).
        line_index: usize,
        start_ms: Option<u64>,
        end_ms: Option<u64>,
        text: String,
    },
    Instrumental {
        start_ms: u64,
        end_ms: u64,
    },
}

/// Active synced playback state along a [`LyricSegment`] timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveLyric {
    /// Lyrics are unsynced or empty.
    None,
    /// Playhead precedes the first timed segment.
    BeforeFirst,
    /// Playhead is on segment `index` (`progress_pct` in `0..=100`).
    Segment {
        index: usize,
        is_instrumental: bool,
        progress_pct: u8,
    },
    /// Playhead is past the final segment.
    AfterLast,
}

/// Returns `true` when a lyric cue represents an instrumental break rather than sung text.
pub fn is_instrumental_marker(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    let unwrapped =
        lower.trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '{' | '}' | '*' | ' '));
    if matches!(
        unwrapped,
        "instrumental" | "instrumental break" | "music" | "interlude" | "music break" | "solo"
    ) {
        return true;
    }
    trimmed.chars().all(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '♪' | '♫'
                    | '♬'
                    | '♩'
                    | '🎵'
                    | '🎶'
                    | '•'
                    | '·'
                    | '…'
                    | '.'
                    | '-'
                    | '—'
                    | '–'
            )
    })
}

/// Converts raw [`MusicLyrics`] into a render-ready timeline, synthesizing instrumental gaps
/// for synced lyrics and preserving plain lines for unsynced fallback.
pub fn build_lyric_timeline(lyrics: &MusicLyrics, track_duration_ms: u64) -> Vec<LyricSegment> {
    if lyrics.lines.is_empty() {
        return Vec::new();
    }

    if !lyrics.synced {
        let mut out = Vec::new();
        let mut line_idx = 0usize;
        for line in &lyrics.lines {
            let text = line.text.trim();
            if text.is_empty() {
                continue;
            }
            out.push(LyricSegment::Line {
                line_index: line_idx,
                start_ms: None,
                end_ms: None,
                text: text.to_string(),
            });
            line_idx += 1;
        }
        return out;
    }

    // Collect timed cues, keeping original ordering when timestamps tie.
    let mut timed: Vec<(u64, Option<u64>, String)> = lyrics
        .lines
        .iter()
        .filter_map(|l| l.start_ms.map(|s| (s, l.end_ms, l.text.trim().to_string())))
        .collect();

    if timed.is_empty() {
        // Marked synced but no timestamps present -> fall back gracefully to plain lines.
        let mut out = Vec::new();
        let mut line_idx = 0usize;
        for line in &lyrics.lines {
            let text = line.text.trim();
            if text.is_empty() {
                continue;
            }
            out.push(LyricSegment::Line {
                line_index: line_idx,
                start_ms: None,
                end_ms: None,
                text: text.to_string(),
            });
            line_idx += 1;
        }
        return out;
    }

    timed.sort_by_key(|(start, _, _)| *start);

    let mut segments: Vec<LyricSegment> = Vec::with_capacity(timed.len() + 4);
    let mut line_idx = 0usize;

    let push_instrumental = |segs: &mut Vec<LyricSegment>, start: u64, end: u64| {
        if end <= start {
            return;
        }
        if let Some(LyricSegment::Instrumental {
            end_ms: prev_end, ..
        }) = segs.last_mut()
        {
            *prev_end = (*prev_end).max(end);
        } else {
            segs.push(LyricSegment::Instrumental {
                start_ms: start,
                end_ms: end,
            });
        }
    };

    if timed[0].0 >= INSTRUMENTAL_GAP_MIN_MS {
        push_instrumental(&mut segments, 0, timed[0].0);
    }

    let mut prev_end_ms: Option<u64> = None;

    for i in 0..timed.len() {
        let (start_ms, raw_end, ref text) = timed[i];
        let next_start = timed.get(i + 1).map(|(ns, _, _)| *ns);
        let inferred_end = raw_end
            .filter(|&e| e > start_ms)
            .or_else(|| next_start.filter(|&ns| ns > start_ms))
            .unwrap_or_else(|| {
                if track_duration_ms > start_ms {
                    track_duration_ms
                } else {
                    start_ms.saturating_add(4_000)
                }
            });

        if let Some(prev_end) = prev_end_ms {
            if start_ms.saturating_sub(prev_end) >= INSTRUMENTAL_GAP_MIN_MS {
                push_instrumental(&mut segments, prev_end, start_ms);
            }
        }

        if is_instrumental_marker(text) {
            push_instrumental(&mut segments, start_ms, inferred_end);
        } else {
            segments.push(LyricSegment::Line {
                line_index: line_idx,
                start_ms: Some(start_ms),
                end_ms: Some(inferred_end),
                text: text.clone(),
            });
            line_idx += 1;
        }
        prev_end_ms = Some(prev_end_ms.map_or(inferred_end, |p| p.max(inferred_end)));
    }

    if let Some(last_end) = prev_end_ms {
        if track_duration_ms > last_end
            && track_duration_ms.saturating_sub(last_end) >= INSTRUMENTAL_GAP_MIN_MS
        {
            push_instrumental(&mut segments, last_end, track_duration_ms);
        }
    }

    segments
}

/// Computes the active synced lyric segment and fill progress at `position_ms`.
pub fn active_lyric_at(timeline: &[LyricSegment], position_ms: u64) -> ActiveLyric {
    if timeline.is_empty() {
        return ActiveLyric::None;
    }

    let mut any_timed = false;
    let mut first_start = u64::MAX;
    let mut best_match: Option<(usize, u64, u64, bool)> = None;
    let mut last_started: Option<(usize, u64, u64, bool)> = None;

    for (idx, seg) in timeline.iter().enumerate() {
        let (start, end, is_inst) = match seg {
            LyricSegment::Line {
                start_ms: Some(s),
                end_ms,
                ..
            } => (*s, end_ms.unwrap_or(s.saturating_add(4_000)), false),
            LyricSegment::Line { start_ms: None, .. } => continue,
            LyricSegment::Instrumental { start_ms, end_ms } => (*start_ms, *end_ms, true),
        };
        any_timed = true;
        first_start = first_start.min(start);

        if position_ms >= start {
            last_started = Some((idx, start, end, is_inst));
            if position_ms < end {
                // Later overlapping start wins so overlapping vocal phrases advance cleanly.
                best_match = Some((idx, start, end, is_inst));
            }
        }
    }

    if !any_timed {
        return ActiveLyric::None;
    }
    if position_ms < first_start {
        return ActiveLyric::BeforeFirst;
    }

    if let Some((index, start, end, is_instrumental)) = best_match {
        let span = end.saturating_sub(start).max(1);
        let elapsed = position_ms.saturating_sub(start).min(span);
        let progress_pct = ((elapsed.saturating_mul(100)) / span).min(100) as u8;
        return ActiveLyric::Segment {
            index,
            is_instrumental,
            progress_pct,
        };
    }

    if let Some((index, _start, end, is_instrumental)) = last_started {
        // Hold the previous line through short breath gaps (< INSTRUMENTAL_GAP_MIN_MS) so the
        // highlight never flickers off between consecutive lines.
        let next_start = timeline.get(index + 1).and_then(|s| match s {
            LyricSegment::Line { start_ms, .. } => *start_ms,
            LyricSegment::Instrumental { start_ms, .. } => Some(*start_ms),
        });
        if next_start.is_some_and(|ns| position_ms < ns) {
            return ActiveLyric::Segment {
                index,
                is_instrumental,
                progress_pct: 100,
            };
        }
        if position_ms <= end.saturating_add(1_500) {
            return ActiveLyric::Segment {
                index,
                is_instrumental,
                progress_pct: 100,
            };
        }
        return ActiveLyric::AfterLast;
    }

    ActiveLyric::None
}

/// Pure state machine managing lyrics auto-scroll yield on manual scrolling and timed resume.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AutoScrollState {
    pub auto_scroll: bool,
    pub user_scrolled_at_ms: Option<f64>,
    pub programmatic_until_ms: f64,
}

impl Default for AutoScrollState {
    fn default() -> Self {
        Self {
            auto_scroll: true,
            user_scrolled_at_ms: None,
            programmatic_until_ms: 0.0,
        }
    }
}

impl AutoScrollState {
    /// Marks a programmatic scroll at `now_ms` so the resulting `scroll` event is ignored.
    pub fn on_programmatic_scroll(&mut self, now_ms: f64) {
        self.programmatic_until_ms = now_ms + PROGRAMMATIC_SCROLL_GUARD_MS;
    }

    /// Called on DOM `scroll` events from the lyrics container.
    pub fn on_scroll_event(&mut self, now_ms: f64) {
        if now_ms <= self.programmatic_until_ms {
            return;
        }
        self.auto_scroll = false;
        self.user_scrolled_at_ms = Some(now_ms);
    }

    /// Called on explicit manual scroll gestures (`wheel`, `touchmove`).
    pub fn on_user_gesture(&mut self, now_ms: f64) {
        self.auto_scroll = false;
        self.user_scrolled_at_ms = Some(now_ms);
    }

    /// Evaluates whether the quiet window has elapsed and auto-scroll should resume.
    /// Returns `true` on the transition from yielded back to active.
    pub fn tick(&mut self, now_ms: f64) -> bool {
        if self.auto_scroll {
            return false;
        }
        if let Some(last) = self.user_scrolled_at_ms {
            if now_ms - last >= AUTO_SCROLL_RESUME_MS as f64 {
                self.auto_scroll = true;
                self.user_scrolled_at_ms = None;
                return true;
            }
        }
        false
    }

    /// Immediately re-enables auto-scroll (e.g. user tapped a line or "Sync to current").
    pub fn resume_now(&mut self) {
        self.auto_scroll = true;
        self.user_scrolled_at_ms = None;
    }
}

/// Contiguous lyric line range (`start..=end` inclusive, capped at [`MAX_SHARE_LYRIC_LINES`])
/// selected for sharing to Chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LyricShareSelection {
    pub range: Option<(usize, usize)>,
}

impl LyricShareSelection {
    /// Toggles or extends selection to `line_idx`, keeping selection contiguous and within
    /// [`MAX_SHARE_LYRIC_LINES`].
    pub fn toggle_line(&mut self, line_idx: usize) {
        match self.range {
            None => {
                self.range = Some((line_idx, line_idx));
            }
            Some((start, end)) if start == end && start == line_idx => {
                self.range = None;
            }
            Some((start, end)) if line_idx == start => {
                self.range = Some((start + 1, end));
            }
            Some((start, end)) if line_idx == end => {
                self.range = Some((start, end - 1));
            }
            Some((start, end)) if line_idx > start && line_idx < end => {
                // Shrink to start..=line_idx when tapping inside an active span.
                self.range = Some((start, line_idx));
            }
            Some((start, end)) => {
                let new_start = start.min(line_idx);
                let new_end = end.max(line_idx);
                if new_end - new_start < MAX_SHARE_LYRIC_LINES {
                    self.range = Some((new_start, new_end));
                } else if line_idx > end {
                    // Slide window forward to end at `line_idx`.
                    let clamped_start = line_idx + 1 - MAX_SHARE_LYRIC_LINES;
                    self.range = Some((clamped_start, line_idx));
                } else {
                    // Slide window backward to start at `line_idx`.
                    let clamped_end = line_idx + MAX_SHARE_LYRIC_LINES - 1;
                    self.range = Some((line_idx, clamped_end));
                }
            }
        }
    }

    pub fn contains(&self, line_idx: usize) -> bool {
        self.range
            .is_some_and(|(s, e)| line_idx >= s && line_idx <= e)
    }

    pub fn count(&self) -> usize {
        self.range.map_or(0, |(s, e)| e - s + 1)
    }

    pub fn clear(&mut self) {
        self.range = None;
    }

    /// Collects the selected lyric texts in timeline order.
    pub fn selected_texts<'a>(&self, timeline: &'a [LyricSegment]) -> Vec<&'a str> {
        let Some((start, end)) = self.range else {
            return Vec::new();
        };
        timeline
            .iter()
            .filter_map(|seg| match seg {
                LyricSegment::Line {
                    line_index, text, ..
                } if *line_index >= start && *line_index <= end => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// Builds a colon-free Chat [`MediaRef`] for a [`MusicTrack`].
pub fn track_share_media_ref(track: &MusicTrack) -> MediaRef {
    MediaRef {
        item_id: music_chat_media_id("track", &track.track_ref),
        title: track.title.clone(),
        kind: MediaKind::Music,
        subtitle: Some(track.artist_display()),
        year: track.year.map(u32::from),
        tmdb_id: None,
    }
}

/// Formats selected lyric lines as a clean quoted excerpt ready for the Discuss composer.
pub fn format_lyric_share_body(track: &MusicTrack, lines: &[&str]) -> String {
    let mut quoted = String::new();
    let mut total_chars = 0usize;
    for raw in lines {
        let clean = raw.trim();
        if clean.is_empty() {
            continue;
        }
        let line_len = clean.chars().count();
        if !quoted.is_empty() && total_chars + line_len + 1 > MAX_SHARE_LYRIC_CHARS {
            break;
        }
        if !quoted.is_empty() {
            quoted.push('\n');
            total_chars += 1;
        }
        quoted.push_str("> ");
        if total_chars + line_len > MAX_SHARE_LYRIC_CHARS {
            let take = MAX_SHARE_LYRIC_CHARS.saturating_sub(total_chars).max(1);
            let truncated: String = clean.chars().take(take).collect();
            quoted.push_str(truncated.trim_end());
            quoted.push('…');
            break;
        }
        quoted.push_str(clean);
        total_chars += line_len;
    }

    if quoted.is_empty() {
        return format!("Listening to {} by {}", track.title, track.artist_display());
    }
    format!("{quoted}\n{} · {}", track.title, track.artist_display())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LyricsFetchState {
    Idle,
    Loading,
    Ready(MusicLyrics),
    Error(String),
}

/// How much of a line below the edge is cut off so that only whole rows of text show, or `None`
/// when not even one row fits. `room` is the space from the top of the line to the edge.
fn cut_after_whole_rows(height: f64, room: f64, row: f64, pad: f64) -> Option<f64> {
    if row <= 0.0 {
        return None;
    }
    let rows = ((room - pad) / row).floor();
    (rows >= 1.0).then(|| (height - pad - rows * row).max(0.0))
}

/// Takes lines that do not fit whole out of view, so that no line is cut at the edges. The last one
/// still shows the rows that fit, dimmed: it says that the lyrics go on.
fn hide_cut_lines(view: &web_sys::Element) {
    let frame = view.get_bounding_client_rect();
    let Ok(lines) = view.query_selector_all(".mu-lyric-line, .mu-lyric-instrumental") else {
        return;
    };
    for line in (0..lines.length())
        .filter_map(|i| lines.item(i))
        .filter_map(|node| node.dyn_into::<web_sys::Element>().ok())
    {
        let rect = line.get_bounding_client_rect();
        // The text starts a few pixels inside the line; a line taller than the view stays.
        let cut = rect.height() < frame.height() * 0.6
            && (rect.top() + 6.0 < frame.top() || rect.bottom() - 6.0 > frame.bottom());
        let below = (cut && rect.top() + 6.0 >= frame.top())
            .then(|| {
                let row = window()
                    .get_computed_style(&line)
                    .ok()
                    .flatten()
                    .and_then(|s| s.get_property_value("line-height").ok())
                    .and_then(|v| v.trim_end_matches("px").parse::<f64>().ok())
                    .unwrap_or_default();
                cut_after_whole_rows(rect.height(), frame.bottom() - rect.top(), row, 6.0)
            })
            .flatten();
        if let Some(html) = line.dyn_ref::<web_sys::HtmlElement>() {
            let style = html.style();
            let _ = match below {
                Some(px) => style.set_property("--mu-cut", &format!("{px:.1}px")),
                None => style.remove_property("--mu-cut").map(|_| ()),
            };
        }
        let _ = match (cut, below) {
            (false, _) => line.remove_attribute("data-cut"),
            (true, Some(_)) => line.set_attribute("data-cut", "rows"),
            (true, None) => line.set_attribute("data-cut", ""),
        };
    }
}

/// The scroll position closest to `top` at which a line starts: a line that begins above the edge
/// is taken out of view (see `hide_cut_lines`) and would leave a hole there.
fn line_start_near(view: &web_sys::Element, top: f64) -> f64 {
    let Ok(lines) = view.query_selector_all(".mu-lyric-line, .mu-lyric-instrumental") else {
        return top;
    };
    let shift = f64::from(view.scroll_top()) - view.get_bounding_client_rect().top();
    let starts = (0..lines.length())
        .filter_map(|i| lines.item(i))
        .filter_map(|node| node.dyn_into::<web_sys::Element>().ok())
        .map(|line| line.get_bounding_client_rect().top() + shift);
    nearest_start(starts, top)
}

/// Above the first line there is only the page's own margin, so that counts as the start.
fn nearest_start(starts: impl Iterator<Item = f64>, top: f64) -> f64 {
    starts
        .enumerate()
        .map(|(i, start)| if i == 0 { 0.0 } else { start })
        .min_by(|a, b| (a - top).abs().total_cmp(&(b - top).abs()))
        .unwrap_or(top)
}

/// Synced and plain lyrics panel rendered inside Now Playing.
#[component]
pub fn MusicLyricsPanel(music: MusicUiContext) -> impl IntoView {
    let app = use_context::<crate::AppContext>();
    let fetch_state = RwSignal::new(LyricsFetchState::Idle);
    let reload_nonce = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    let scroll_ref = NodeRef::<leptos::html::Div>::new();
    let scroll_state = StoredValue::new(AutoScrollState::default());
    let scroll_yielded = RwSignal::new(false);
    let share_mode = RwSignal::new(false);
    let selection = RwSignal::new(LyricShareSelection::default());
    let last_scrolled_seg = StoredValue::new(None::<usize>);

    let current_track = Memo::new(move |_| {
        music.queue.with(|q| {
            let idx = q.current? as usize;
            q.items.get(idx).map(|e| e.track.clone())
        })
    });

    let current_track_ref =
        Memo::new(move |_| current_track.with(|t| t.as_ref().map(|x| x.track_ref.clone())));

    // Fetch lyrics whenever the active track changes or user clicks Retry.
    Effect::new(move |_| {
        let _nonce = reload_nonce.get();
        let track_ref = current_track_ref.get();
        share_mode.set(false);
        selection.set(LyricShareSelection::default());
        scroll_state.set_value(AutoScrollState::default());
        scroll_yielded.set(false);
        last_scrolled_seg.set_value(None);

        let Some(tref) = track_ref else {
            canceler.with_value(RequestCanceler::abort);
            fetch_state.set(LyricsFetchState::Idle);
            return;
        };

        fetch_state.set(LyricsFetchState::Loading);
        let req_canceler = canceler.get_value();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/tracks/{}/lyrics",
                encode_uri_component(&tref)
            );
            let Some(res) = get_json_cancellable::<MusicLyrics>(&url, &req_canceler).await else {
                return;
            };
            match res {
                Ok(lyrics) => {
                    let _ = fetch_state.try_set(LyricsFetchState::Ready(lyrics));
                }
                Err(err) => {
                    let _ = fetch_state.try_set(LyricsFetchState::Error(err.message));
                }
            }
        });
    });

    // Periodic timer that automatically resumes synced auto-scroll after user inactivity.
    let resume_tick = StoredValue::new_local(None::<Interval>);
    {
        let interval = Interval::new(500, move || {
            let now = js_sys::Date::now();
            let resumed = scroll_state
                .try_update_value(|s| s.tick(now))
                .unwrap_or(false);
            if resumed {
                let _ = scroll_yielded.try_set(false);
                // Force re-center on the active segment immediately.
                let _ = last_scrolled_seg.try_set_value(None);
            }
        });
        resume_tick.set_value(Some(interval));
    }

    on_cleanup(move || {
        resume_tick.set_value(None);
        canceler.with_value(RequestCanceler::abort);
    });

    let timeline = Memo::new(move |_| {
        let dur = music.duration_ms.get();
        fetch_state.with(|st| match st {
            LyricsFetchState::Ready(lyrics) => build_lyric_timeline(lyrics, dur),
            _ => Vec::new(),
        })
    });

    let is_synced = Memo::new(move |_| {
        fetch_state.with(|st| matches!(st, LyricsFetchState::Ready(l) if l.synced))
            && timeline.with(|tl| {
                tl.iter().any(|s| {
                    matches!(
                        s,
                        LyricSegment::Line {
                            start_ms: Some(_),
                            ..
                        } | LyricSegment::Instrumental { .. }
                    )
                })
            })
    });

    let source_label = Memo::new(move |_| {
        fetch_state.with(|st| match st {
            LyricsFetchState::Ready(l) => l.source.clone(),
            _ => None,
        })
    });

    let active = Memo::new(move |_| {
        if !is_synced.get() {
            return ActiveLyric::None;
        }
        let pos = music.position_ms.get();
        timeline.with(|tl| active_lyric_at(tl, pos))
    });

    let center_segment = move |seg_idx: usize| -> bool {
        let Some(container) = scroll_ref.get_untracked() else {
            return false;
        };
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return false;
        };
        let target_id = format!("mu-lyric-seg-{seg_idx}");
        let Some(el) = doc
            .get_element_by_id(&target_id)
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
        else {
            return false;
        };
        let container_rect = container.get_bounding_client_rect();
        let el_rect = el.get_bounding_client_rect();
        let current_top = f64::from(container.scroll_top());
        let relative_top = el_rect.top() - container_rect.top() + current_top;
        let desired_top = line_start_near(
            container.as_ref(),
            (relative_top - container_rect.height() * 0.36 + el_rect.height() * 0.5).max(0.0),
        );
        scroll_state.update_value(|s| s.on_programmatic_scroll(js_sys::Date::now()));
        container.set_scroll_top(desired_top.round() as i32);
        hide_cut_lines(container.as_ref());
        true
    };

    // Auto-scroll to active lyric segment whenever it changes (unless yielded or selecting to share).
    Effect::new(move |_| {
        let yielded = scroll_yielded.get();
        let selecting = share_mode.get();
        let act = active.get();
        if yielded || selecting {
            return;
        }
        if let ActiveLyric::Segment { index, .. } = act {
            if last_scrolled_seg.try_get_value().flatten() != Some(index) {
                if center_segment(index) {
                    last_scrolled_seg.set_value(Some(index));
                } else {
                    spawn_local(async move {
                        TimeoutFuture::new(0).await;
                        if !scroll_yielded.try_get_untracked().unwrap_or(true)
                            && !share_mode.try_get_untracked().unwrap_or(true)
                            && center_segment(index)
                        {
                            let _ = last_scrolled_seg.try_set_value(Some(index));
                        }
                    });
                }
            }
        }
    });

    // Look again at which lines fit whenever lyrics finish loading or the layout changes.
    Effect::new(move |_| {
        let _st = fetch_state.get();
        let _tl = timeline.with(Vec::len);
        let _share = share_mode.get();
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if let Some(container) = scroll_ref.try_get_untracked().flatten() {
                hide_cut_lines(container.as_ref());
            }
        });
    });

    let has_vocal_lines = Memo::new(move |_| {
        timeline.with(|tl| tl.iter().any(|s| matches!(s, LyricSegment::Line { .. })))
    });

    let on_share_to_chat = move |_| {
        let Some(track) = current_track.get_untracked() else {
            return;
        };
        let sel = selection.get_untracked();
        let body = timeline.with_untracked(|tl| {
            let texts = sel.selected_texts(tl);
            format_lyric_share_body(&track, &texts)
        });
        let media_ref = track_share_media_ref(&track);
        share_mode.set(false);
        selection.set(LyricShareSelection::default());
        if let Some(a) = app {
            a.open_discuss_with_media_ref_and_body(media_ref, Some(body));
        } else {
            music.close_now_playing();
        }
    };

    let on_copy_selected = move |_| {
        let Some(track) = current_track.get_untracked() else {
            return;
        };
        let sel = selection.get_untracked();
        let body = timeline.with_untracked(|tl| {
            let texts = sel.selected_texts(tl);
            format_lyric_share_body(&track, &texts)
        });
        spawn_local(async move {
            let copied = copy_to_clipboard(&body).await;
            if let Some(a) = app {
                if copied {
                    a.show_toast("ok", "Lyrics copied to clipboard.");
                } else {
                    a.show_toast("warn", "Could not copy lyrics to clipboard.");
                }
            }
        });
    };

    view! {
        <section class="mu-lyrics-panel" aria-label="Lyrics">
            <header class="mu-lyrics-head">
                <div class="mu-lyrics-title-group">
                    <h2 class="mu-lyrics-heading">"Lyrics"</h2>
                    {move || {
                        if matches!(fetch_state.get(), LyricsFetchState::Ready(_)) && has_vocal_lines.get() {
                            let label = if is_synced.get() { "Time-synced" } else { "Plain text" };
                            Some(view! { <span class="mu-lyrics-badge">{label}</span> })
                        } else {
                            None
                        }
                    }}
                </div>

                <div class="mu-lyrics-actions">
                    <Show when=move || scroll_yielded.get() && is_synced.get() && !share_mode.get()>
                        <button
                            type="button"
                            class="mu-np-pill-btn"
                            on:click=move |_| {
                                scroll_state.update_value(AutoScrollState::resume_now);
                                scroll_yielded.set(false);
                                last_scrolled_seg.set_value(None);
                                if let ActiveLyric::Segment { index, .. } = active.get_untracked() {
                                    center_segment(index);
                                }
                            }
                        >
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            <span>"Sync"</span>
                        </button>
                    </Show>

                    <Show when=move || has_vocal_lines.get()>
                        <button
                            type="button"
                            class="mu-np-pill-btn"
                            class:mu-np-pill-btn--active=move || share_mode.get()
                            aria-pressed=move || share_mode.get().to_string()
                            on:click=move |_| {
                                let next = !share_mode.get_untracked();
                                share_mode.set(next);
                                if !next {
                                    selection.set(LyricShareSelection::default());
                                }
                            }
                        >
                            <Icon name=IconName::Share2 class="af-icon--sm" />
                            <span>{move || if share_mode.get() { "Done" } else { "Share Lyrics" }}</span>
                        </button>
                    </Show>
                </div>
            </header>

            <Show when=move || share_mode.get()>
                <div class="mu-lyrics-share-bar" role="region" aria-label="Share lyrics">
                    <span class="mu-lyrics-share-hint">
                        {move || {
                            let n = selection.with(LyricShareSelection::count);
                            if n == 0 {
                                format!("Tap up to {MAX_SHARE_LYRIC_LINES} lines to quote")
                            } else {
                                format!("{n} of {MAX_SHARE_LYRIC_LINES} lines selected")
                            }
                        }}
                    </span>
                    <div class="mu-lyrics-share-btns">
                        <button
                            type="button"
                            class="af-v2-btn"
                            disabled=move || selection.with(|s| s.count() == 0)
                            on:click=on_copy_selected
                        >
                            <Icon name=IconName::Copy class="af-icon--sm" />
                            <span>"Copy"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn-primary"
                            disabled=move || selection.with(|s| s.count() == 0)
                            on:click=on_share_to_chat
                        >
                            <Icon name=IconName::Send class="af-icon--sm" />
                            <span>"Share to Chat"</span>
                        </button>
                    </div>
                </div>
            </Show>

            <div
                class="mu-lyrics-scroll"
                node_ref=scroll_ref
                tabindex="0"
                aria-label="Lyrics lines"
                on:wheel=move |_| {
                    if is_synced.get_untracked() {
                        scroll_state.update_value(|s| s.on_user_gesture(js_sys::Date::now()));
                        scroll_yielded.set(true);
                    }
                }
                on:touchmove=move |_| {
                    if is_synced.get_untracked() {
                        scroll_state.update_value(|s| s.on_user_gesture(js_sys::Date::now()));
                        scroll_yielded.set(true);
                    }
                }
                on:scroll=move |_| {
                    if let Some(container) = scroll_ref.get_untracked() {
                        hide_cut_lines(container.as_ref());
                    }
                    if is_synced.get_untracked() {
                        let now = js_sys::Date::now();
                        let yielded = scroll_state
                            .try_update_value(|s| {
                                s.on_scroll_event(now);
                                !s.auto_scroll
                            })
                            .unwrap_or(false);
                        if yielded {
                            scroll_yielded.set(true);
                        }
                    }
                }
            >
                {move || match fetch_state.get() {
                    LyricsFetchState::Idle => view! {
                        <div class="mu-lyrics-empty">
                            <Icon name=IconName::Quote class="af-icon--lg" />
                            <p class="mu-lyrics-empty-title">"No song playing"</p>
                            <p class="mu-lyrics-empty-hint">"Start a song to follow along with its lyrics."</p>
                        </div>
                    }.into_any(),
                    LyricsFetchState::Loading => view! {
                        <div class="mu-lyrics-loading" role="status" aria-label="Loading lyrics">
                            <span class="mu-lyrics-skel mu-lyrics-skel--lg" aria-hidden="true"></span>
                            <span class="mu-lyrics-skel mu-lyrics-skel--md" aria-hidden="true"></span>
                            <span class="mu-lyrics-skel mu-lyrics-skel--lg" aria-hidden="true"></span>
                            <span class="mu-lyrics-skel mu-lyrics-skel--sm" aria-hidden="true"></span>
                            <span class="mu-lyrics-skel mu-lyrics-skel--md" aria-hidden="true"></span>
                            <span class="mu-lyrics-skel mu-lyrics-skel--lg" aria-hidden="true"></span>
                        </div>
                    }.into_any(),
                    LyricsFetchState::Error(msg) => view! {
                        <div class="mu-lyrics-empty" role="alert">
                            <Icon name=IconName::TriangleAlert class="af-icon--lg" />
                            <p class="mu-lyrics-empty-title">"Couldn't load lyrics"</p>
                            <p class="mu-lyrics-empty-hint">{msg}</p>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| reload_nonce.update(|n| *n = n.wrapping_add(1))
                            >
                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                <span>"Try Again"</span>
                            </button>
                        </div>
                    }.into_any(),
                    LyricsFetchState::Ready(_) => {
                        let segs = timeline.get();
                        if segs.is_empty() {
                            return view! {
                                <div class="mu-lyrics-empty">
                                    <Icon name=IconName::Music class="af-icon--lg" />
                                    <p class="mu-lyrics-empty-title">"Lyrics aren't available"</p>
                                    <p class="mu-lyrics-empty-hint">
                                        "This song is instrumental or has no lyrics provided yet."
                                    </p>
                                </div>
                            }.into_any();
                        }
                        let synced = is_synced.get();
                        let src = source_label.get();
                        view! {
                            <div
                                class="mu-lyrics-list"
                                data-synced=synced.to_string()
                                data-selecting=move || share_mode.get().to_string()
                            >
                                {segs
                                    .into_iter()
                                    .enumerate()
                                    .map(|(seg_idx, seg)| {
                                        let dom_id = format!("mu-lyric-seg-{seg_idx}");
                                        match seg {
                                            LyricSegment::Instrumental { start_ms, .. } => {
                                                let is_active = move || {
                                                    matches!(
                                                        active.get(),
                                                        ActiveLyric::Segment {
                                                            index,
                                                            is_instrumental: true,
                                                            ..
                                                        } if index == seg_idx
                                                    )
                                                };
                                                let pct = move || match active.get() {
                                                    ActiveLyric::Segment {
                                                        index,
                                                        is_instrumental: true,
                                                        progress_pct,
                                                    } if index == seg_idx => progress_pct,
                                                    _ => 0,
                                                };
                                                view! {
                                                    <button
                                                        id=dom_id
                                                        type="button"
                                                        class="mu-lyric-instrumental"
                                                        data-active=move || is_active().to_string()
                                                        aria-label="Instrumental interlude, jump here"
                                                        on:click=move |_| {
                                                            if !share_mode.get_untracked() {
                                                                scroll_state.update_value(AutoScrollState::resume_now);
                                                                scroll_yielded.set(false);
                                                                music.seek_ms(start_ms);
                                                            }
                                                        }
                                                    >
                                                        <span class="mu-lyric-dot" data-lit=move || (pct() >= 10).to_string() aria-hidden="true"></span>
                                                        <span class="mu-lyric-dot" data-lit=move || (pct() >= 45).to_string() aria-hidden="true"></span>
                                                        <span class="mu-lyric-dot" data-lit=move || (pct() >= 78).to_string() aria-hidden="true"></span>
                                                    </button>
                                                }.into_any()
                                            }
                                            LyricSegment::Line {
                                                line_index,
                                                start_ms,
                                                text,
                                                ..
                                            } => {
                                                let line_state = move || {
                                                    if !synced {
                                                        return "plain";
                                                    }
                                                    match active.get() {
                                                        ActiveLyric::Segment { index, .. } if index == seg_idx => "active",
                                                        ActiveLyric::Segment { index, .. } if seg_idx < index => "past",
                                                        ActiveLyric::AfterLast => "past",
                                                        _ => "upcoming",
                                                    }
                                                };
                                                let selected = move || selection.with(|s| s.contains(line_index));
                                                view! {
                                                    <button
                                                        id=dom_id
                                                        type="button"
                                                        class="mu-lyric-line"
                                                        data-state=line_state
                                                        data-selected=move || selected().to_string()
                                                        aria-current=move || (line_state() == "active").then_some("true")
                                                        aria-pressed=move || share_mode.get().then(|| selected().to_string())
                                                        disabled=move || !synced && !share_mode.get()
                                                        on:click=move |_| {
                                                            if share_mode.get_untracked() {
                                                                selection.update(|s| s.toggle_line(line_index));
                                                            } else if let Some(ms) = start_ms {
                                                                scroll_state.update_value(AutoScrollState::resume_now);
                                                                scroll_yielded.set(false);
                                                                music.seek_ms(ms);
                                                            }
                                                        }
                                                    >
                                                        <Show when=move || share_mode.get()>
                                                            <span
                                                                class="mu-lyric-select-mark"
                                                                data-selected=move || selected().to_string()
                                                                aria-hidden="true"
                                                            >
                                                                <Show when=selected>
                                                                    <Icon name=IconName::Check class="af-icon--xs" />
                                                                </Show>
                                                            </span>
                                                        </Show>
                                                        <span class="mu-lyric-text">{text}</span>
                                                    </button>
                                                }.into_any()
                                            }
                                        }
                                    })
                                    .collect_view()}
                                {src.map(|s| view! { <p class="mu-lyrics-source">{s}</p> })}
                            </div>
                        }.into_any()
                    }
                }}
            </div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MusicArtistRef, MusicLyricLine};

    #[test]
    fn a_line_at_the_bottom_shows_whole_rows_only() {
        // Two rows of 30 with 6 above and below: 72 high.
        assert_eq!(cut_after_whole_rows(72.0, 50.0, 30.0, 6.0), Some(36.0));
        assert_eq!(cut_after_whole_rows(72.0, 67.0, 30.0, 6.0), Some(6.0));
        assert_eq!(cut_after_whole_rows(72.0, 35.0, 30.0, 6.0), None);
        assert_eq!(cut_after_whole_rows(72.0, 50.0, 0.0, 6.0), None);
    }

    #[test]
    fn lyrics_scroll_to_the_start_of_a_line() {
        let starts = [12.0, 80.0, 148.0, 260.0];
        let at = |top| nearest_start(starts.into_iter(), top);
        assert_eq!(at(0.0), 0.0);
        assert_eq!(at(30.0), 0.0);
        assert_eq!(at(100.0), 80.0);
        assert_eq!(at(130.0), 148.0);
        assert_eq!(at(900.0), 260.0);
        assert_eq!(nearest_start(std::iter::empty(), 42.0), 42.0);
    }

    fn sample_synced_lyrics() -> MusicLyrics {
        MusicLyrics {
            synced: true,
            lines: vec![
                MusicLyricLine {
                    start_ms: Some(6_000),
                    end_ms: Some(10_000),
                    text: "City lights hum low".to_string(),
                },
                MusicLyricLine {
                    start_ms: Some(10_500),
                    end_ms: Some(14_000),
                    text: "Radio towers blinking".to_string(),
                },
                MusicLyricLine {
                    start_ms: Some(21_000),
                    end_ms: Some(25_000),
                    text: "Hold the frequency steady".to_string(),
                },
            ],
            source: Some("Demo".to_string()),
        }
    }

    #[test]
    fn builds_timeline_with_intro_mid_and_outro_instrumental_gaps() {
        let tl = build_lyric_timeline(&sample_synced_lyrics(), 34_000);
        assert_eq!(tl.len(), 6);
        assert_eq!(
            tl[0],
            LyricSegment::Instrumental {
                start_ms: 0,
                end_ms: 6_000
            }
        );
        assert!(matches!(
            tl[1],
            LyricSegment::Line {
                line_index: 0,
                start_ms: Some(6_000),
                ..
            }
        ));
        assert!(matches!(
            tl[2],
            LyricSegment::Line {
                line_index: 1,
                start_ms: Some(10_500),
                ..
            }
        ));
        // 14_000..21_000 is a 7s gap -> Instrumental inserted.
        assert_eq!(
            tl[3],
            LyricSegment::Instrumental {
                start_ms: 14_000,
                end_ms: 21_000
            }
        );
        assert!(matches!(
            tl[4],
            LyricSegment::Line {
                line_index: 2,
                start_ms: Some(21_000),
                ..
            }
        ));
        // 25_000..34_000 trailing 9s gap -> Instrumental inserted.
        assert_eq!(
            tl[5],
            LyricSegment::Instrumental {
                start_ms: 25_000,
                end_ms: 34_000
            }
        );
    }

    #[test]
    fn active_lyric_tracks_lines_short_breaths_and_instrumental_progress() {
        let tl = build_lyric_timeline(&sample_synced_lyrics(), 34_000);

        // Inside intro instrumental at 3s of 6s -> 50%.
        assert_eq!(
            active_lyric_at(&tl, 3_000),
            ActiveLyric::Segment {
                index: 0,
                is_instrumental: true,
                progress_pct: 50
            }
        );

        // Exact line start activates line 0 (segment 1).
        assert_eq!(
            active_lyric_at(&tl, 6_000),
            ActiveLyric::Segment {
                index: 1,
                is_instrumental: false,
                progress_pct: 0
            }
        );

        // Short 500ms breath between line 0 (ends 10_000) and line 1 (starts 10_500) holds line 0.
        assert_eq!(
            active_lyric_at(&tl, 10_250),
            ActiveLyric::Segment {
                index: 1,
                is_instrumental: false,
                progress_pct: 100
            }
        );

        // Mid instrumental at 17_500 of 14_000..21_000 -> 50%.
        assert_eq!(
            active_lyric_at(&tl, 17_500),
            ActiveLyric::Segment {
                index: 3,
                is_instrumental: true,
                progress_pct: 50
            }
        );

        // Past end of track -> AfterLast.
        assert_eq!(active_lyric_at(&tl, 40_000), ActiveLyric::AfterLast);
    }

    #[test]
    fn plain_lyrics_and_instrumental_markers_handled_cleanly() {
        assert!(is_instrumental_marker(""));
        assert!(is_instrumental_marker("♪ ♫"));
        assert!(is_instrumental_marker("[Instrumental]"));
        assert!(!is_instrumental_marker("City lights hum low"));

        let plain = MusicLyrics {
            synced: false,
            lines: vec![
                MusicLyricLine {
                    start_ms: None,
                    end_ms: None,
                    text: "First verse".to_string(),
                },
                MusicLyricLine {
                    start_ms: None,
                    end_ms: None,
                    text: "   ".to_string(),
                },
                MusicLyricLine {
                    start_ms: None,
                    end_ms: None,
                    text: "Second verse".to_string(),
                },
            ],
            source: None,
        };
        let tl = build_lyric_timeline(&plain, 120_000);
        assert_eq!(tl.len(), 2);
        assert_eq!(active_lyric_at(&tl, 15_000), ActiveLyric::None);
    }

    #[test]
    fn auto_scroll_yields_on_user_scroll_ignores_programmatic_and_resumes_after_timeout() {
        let mut st = AutoScrollState::default();
        assert!(st.auto_scroll);

        // Programmatic scroll within guard window does not yield.
        st.on_programmatic_scroll(1_000.0);
        st.on_scroll_event(1_200.0);
        assert!(st.auto_scroll);

        // User scroll after guard window yields.
        st.on_scroll_event(2_000.0);
        assert!(!st.auto_scroll);

        // Before 4.5s quiet window -> stays yielded.
        assert!(!st.tick(6_000.0));
        assert!(!st.auto_scroll);

        // At 4.5s -> resumes automatically.
        assert!(st.tick(6_500.0));
        assert!(st.auto_scroll);
    }

    #[test]
    fn share_selection_enforces_contiguous_cap_and_formats_chat_quote() {
        let mut sel = LyricShareSelection::default();
        sel.toggle_line(2);
        assert_eq!(sel.range, Some((2, 2)));
        sel.toggle_line(4);
        assert_eq!(sel.range, Some((2, 4)));
        assert_eq!(sel.count(), 3);

        // Extending beyond MAX_SHARE_LYRIC_LINES (5) slides cleanly.
        sel.toggle_line(9);
        assert_eq!(sel.range, Some((5, 9)));
        assert_eq!(sel.count(), MAX_SHARE_LYRIC_LINES);

        // Deselecting boundary shrinks.
        sel.toggle_line(5);
        assert_eq!(sel.range, Some((6, 9)));

        let track = MusicTrack {
            track_ref: "trk_demo_001".to_string(),
            title: "Midnight Relay".to_string(),
            artists: vec![MusicArtistRef {
                id: Some("art_01".to_string()),
                name: "The Midnight Signal".to_string(),
            }],
            year: Some(2026),
            ..Default::default()
        };
        let body = format_lyric_share_body(&track, &["Line one", "Line two"]);
        assert_eq!(
            body,
            "> Line one\n> Line two\nMidnight Relay · The Midnight Signal"
        );
        assert_eq!(
            format_lyric_share_body(&track, &[]),
            "Listening to Midnight Relay by The Midnight Signal"
        );
        let mref = track_share_media_ref(&track);
        assert_eq!(mref.kind, MediaKind::Music);
        assert_eq!(mref.item_id.as_deref(), Some("track_trk_demo_001"));
    }
}
