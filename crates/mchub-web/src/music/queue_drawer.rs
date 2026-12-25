//! Up Next / Playing Next queue drawer with pointer drag-and-drop, keyboard reordering,
//! history, "Playing from ...", Autoplay section, and shuffle/repeat toggles.
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{MusicQueueEntry, MusicQueueState, MusicTrack};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::encode_uri_component;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, ExplicitBadge, MusicArtwork, MusicArtworkShape,
};
use crate::music::state::MusicUiContext;

/// Queue entry paired with its absolute index inside `MusicQueueState::items`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedQueueEntry {
    pub queue_index: usize,
    pub entry: MusicQueueEntry,
}

/// Partitioned projection of [`MusicQueueState`] for the queue drawer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueViewSections {
    /// Previously played tracks in this queue, newest-played first.
    pub history: Vec<IndexedQueueEntry>,
    /// Currently active entry.
    pub current: Option<IndexedQueueEntry>,
    /// Explicitly queued / source upcoming entries (non-autoplay).
    pub playing_next: Vec<IndexedQueueEntry>,
    /// Autoplay-appended entries (`source == "autoplay"` or `"autoplay:*"`).
    pub autoplay_next: Vec<IndexedQueueEntry>,
    /// Human-readable `"Playing from ..."` subtitle.
    pub playing_from_label: String,
}

/// Direction for single-step keyboard or button reordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveDirection {
    Up,
    Down,
}

/// Contract: entries added by Autoplay carry `source == "autoplay"` or
/// start with `"autoplay:"`.
pub fn is_autoplay_source(source: &str) -> bool {
    source == "autoplay" || source.starts_with("autoplay:")
}

/// Extracts the playlist ID from a queue entry `source` tag (`playlist:<id>` or `chat:playlist:<id>`).
pub fn playing_from_playlist_id(source: &str) -> Option<&str> {
    let trimmed = source.trim();
    trimmed
        .strip_prefix("playlist:")
        .or_else(|| trimmed.strip_prefix("chat:playlist:"))
        .filter(|id| !id.is_empty())
}

/// Resolves an in-app route for `"Playing from <name>"` so tapping the label in Now Playing
/// opens the originating album, playlist, artist, mix, station, or collection and closes the sheet.
pub fn playing_from_href(source: &str, current_track: Option<&MusicTrack>) -> Option<String> {
    let trimmed = source.trim();
    if is_autoplay_source(trimmed)
        || matches!(
            trimmed,
            "play_next" | "play_last" | "party" | "video" | "replace-preview"
        )
    {
        return None;
    }
    if let Some(id) = trimmed
        .strip_prefix("library:album:")
        .filter(|s| !s.is_empty())
    {
        return Some(format!("/music/library/album/{}", encode_uri_component(id)));
    }
    if let Some(id) = trimmed
        .strip_prefix("library:artist:")
        .filter(|s| !s.is_empty())
    {
        return Some(format!(
            "/music/library/artist/{}",
            encode_uri_component(id)
        ));
    }
    if trimmed == "library:songs" {
        return Some("/music/library/songs".to_string());
    }
    if let Some(id) = trimmed
        .strip_prefix("album:")
        .or_else(|| trimmed.strip_prefix("chat:album:"))
        .filter(|s| !s.is_empty())
    {
        return Some(format!("/music/album/{}", encode_uri_component(id)));
    }
    if let Some(id) = playing_from_playlist_id(trimmed) {
        return Some(format!("/music/playlist/{}", encode_uri_component(id)));
    }
    if let Some(id) = trimmed.strip_prefix("artist:").filter(|s| !s.is_empty()) {
        return Some(format!("/music/artist/{}", encode_uri_component(id)));
    }
    if let Some(slug) = trimmed.strip_prefix("mix:").filter(|s| !s.is_empty()) {
        return Some(format!("/music/mix/{}", encode_uri_component(slug)));
    }
    if let Some(id) = trimmed.strip_prefix("station:").filter(|s| !s.is_empty()) {
        return Some(format!("/music/station/{}", encode_uri_component(id)));
    }
    if is_charts_source(trimmed) {
        return Some("/music/charts".to_string());
    }
    if let Some(token) = trimmed.strip_prefix("mood:").filter(|s| !s.is_empty()) {
        return Some(format!("/music/mood/{}", encode_uri_component(token)));
    }
    if trimmed.starts_with("replay:") {
        return Some("/music/replay".to_string());
    }
    if is_friends_source(trimmed) {
        return Some("/music/friends".to_string());
    }
    if trimmed == "history" {
        return Some("/music/history".to_string());
    }
    if trimmed.is_empty() || trimmed == "album" {
        return current_track
            .and_then(|t| t.album.as_ref())
            .and_then(|a| a.id.as_deref())
            .filter(|id| !id.is_empty())
            .map(|id| format!("/music/album/{}", encode_uri_component(id)));
    }
    if trimmed == "artist" {
        return current_track
            .and_then(|t| t.artists.iter().find_map(|a| a.id.as_deref()))
            .filter(|id| !id.is_empty())
            .map(|id| format!("/music/artist/{}", encode_uri_component(id)));
    }
    None
}

fn is_charts_source(source: &str) -> bool {
    source == "charts" || source.starts_with("charts:") || source.starts_with("shelf:charts")
}

fn is_friends_source(source: &str) -> bool {
    source == "friends" || source.starts_with("friends:") || source == "for-you:friends"
}

/// Formats a queue entry's `source` tag into an Apple-Music-style `"Playing from ..."` label.
pub fn format_playing_from(source: &str, current_track: Option<&MusicTrack>) -> String {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return current_track
            .and_then(|t| t.album.as_ref())
            .map(|a| format!("Playing from {}", a.name))
            .unwrap_or_else(|| "Playing Next".to_string());
    }
    if is_autoplay_source(trimmed) {
        return "Playing from Autoplay".to_string();
    }
    if trimmed == "play_next" || trimmed == "play_last" {
        return "Playing from Queue".to_string();
    }
    if trimmed == "album"
        || trimmed.starts_with("album:")
        || trimmed.starts_with("chat:album:")
        || trimmed.starts_with("library:album:")
    {
        if let Some(name) = current_track
            .and_then(|t| t.album.as_ref())
            .map(|a| a.name.trim())
            .filter(|n| !n.is_empty())
        {
            return format!("Playing from {name}");
        }
        return "Playing from Album".to_string();
    }
    if trimmed == "artist"
        || trimmed.starts_with("artist:")
        || trimmed.starts_with("library:artist:")
    {
        if let Some(name) = current_track
            .map(MusicTrack::artist_display)
            .filter(|n| !n.is_empty() && n != "Unknown Artist")
        {
            return format!("Playing from {name}");
        }
        return "Playing from Artist".to_string();
    }
    if trimmed == "station" || trimmed.starts_with("station:") {
        if let Some(rest) = trimmed.strip_prefix("station:track:") {
            let _ = rest;
            if let Some(t) = current_track {
                return format!("Playing {} Station", t.title);
            }
        }
        return "Playing from Station".to_string();
    }
    if let Some(pid) = playing_from_playlist_id(trimmed) {
        if pid == "favorites" {
            return "Playing from Favorites".to_string();
        }
        return "Playing from Playlist".to_string();
    }
    if trimmed == "playlist" {
        return "Playing from Playlist".to_string();
    }
    if trimmed == "radio" || trimmed.starts_with("radio:") {
        return "Playing from Radio".to_string();
    }
    if trimmed == "library" || trimmed.starts_with("library:") {
        return "Playing from Library".to_string();
    }
    if trimmed == "search" || trimmed.starts_with("search:") {
        return "Playing from Search".to_string();
    }
    if is_friends_source(trimmed) {
        return "Playing from Friends".to_string();
    }
    if trimmed == "for_you" || trimmed.starts_with("for-you:") || trimmed.starts_with("mix:") {
        return "Playing from Made for You".to_string();
    }
    if is_charts_source(trimmed) {
        return "Playing from Charts".to_string();
    }
    if trimmed.starts_with("mood:") {
        return "Playing from Moods & Genres".to_string();
    }
    if trimmed.starts_with("replay:") {
        return "Playing from Replay".to_string();
    }
    if trimmed == "history" {
        return "Playing from History".to_string();
    }
    if trimmed.starts_with("Playing ") {
        return trimmed.to_string();
    }
    if trimmed == "party" {
        return "Playing from Listen Together".to_string();
    }
    // Every other tag (`shelf:<id>`, `see_all:<id>`, ...) is an id, not a name.
    "Playing from Music".to_string()
}

/// Splits a [`MusicQueueState`] into History, Current, Playing Next, and Autoplay sections.
pub fn partition_queue(state: &MusicQueueState) -> QueueViewSections {
    if state.items.is_empty() {
        return QueueViewSections {
            playing_from_label: "Queue is empty".to_string(),
            ..Default::default()
        };
    }

    let cur_idx = state
        .current
        .map(|c| (c as usize).min(state.items.len().saturating_sub(1)));

    let mut history = Vec::new();
    let mut current = None;
    let mut playing_next = Vec::new();
    let mut autoplay_next = Vec::new();

    match cur_idx {
        Some(ci) => {
            // History: items before current, ordered most-recently-played first.
            for idx in (0..ci).rev() {
                history.push(IndexedQueueEntry {
                    queue_index: idx,
                    entry: state.items[idx].clone(),
                });
            }
            let cur_entry = state.items[ci].clone();
            let label = format_playing_from(&cur_entry.source, Some(&cur_entry.track));
            current = Some(IndexedQueueEntry {
                queue_index: ci,
                entry: cur_entry,
            });
            for (idx, item) in state.items.iter().enumerate().skip(ci + 1) {
                let indexed = IndexedQueueEntry {
                    queue_index: idx,
                    entry: item.clone(),
                };
                if is_autoplay_source(&indexed.entry.source) {
                    autoplay_next.push(indexed);
                } else {
                    playing_next.push(indexed);
                }
            }
            QueueViewSections {
                history,
                current,
                playing_next,
                autoplay_next,
                playing_from_label: label,
            }
        }
        None => {
            for (idx, entry) in state.items.iter().cloned().enumerate() {
                let indexed = IndexedQueueEntry {
                    queue_index: idx,
                    entry,
                };
                if is_autoplay_source(&indexed.entry.source) {
                    autoplay_next.push(indexed);
                } else {
                    playing_next.push(indexed);
                }
            }
            QueueViewSections {
                history,
                current,
                playing_next,
                autoplay_next,
                playing_from_label: "Playing Next".to_string(),
            }
        }
    }
}

/// Computes the absolute queue destination index for moving `entry_id` one step within `section`,
/// ensuring entries never cross out of Playing Next into History or over the current track.
pub fn compute_reorder_target(
    section: &[IndexedQueueEntry],
    entry_id: &str,
    direction: MoveDirection,
) -> Option<usize> {
    let pos = section.iter().position(|e| e.entry.entry_id == entry_id)?;
    let target_pos = match direction {
        MoveDirection::Up => pos.checked_sub(1)?,
        MoveDirection::Down => {
            let next = pos + 1;
            if next < section.len() {
                next
            } else {
                return None;
            }
        }
    };
    section.get(target_pos).map(|e| e.queue_index)
}

/// Given pointer Y and vertical row midpoints for a section, returns the section index where the
/// dragged row should land (`0..section.len()`).
pub fn compute_drag_drop_section_index(pointer_y: f64, row_midpoints_y: &[f64]) -> Option<usize> {
    if row_midpoints_y.is_empty() {
        return None;
    }
    for (idx, &mid) in row_midpoints_y.iter().enumerate() {
        if pointer_y < mid {
            return Some(idx);
        }
    }
    Some(row_midpoints_y.len() - 1)
}

/// Maps a section-local drop index back to the absolute queue index for `music.move_entry`.
pub fn drag_target_queue_index(
    section: &[IndexedQueueEntry],
    dragged_entry_id: &str,
    drop_section_idx: usize,
) -> Option<usize> {
    let from_pos = section
        .iter()
        .position(|e| e.entry.entry_id == dragged_entry_id)?;
    let clamped_pos = drop_section_idx.min(section.len().saturating_sub(1));
    if from_pos == clamped_pos {
        return None;
    }
    section.get(clamped_pos).map(|e| e.queue_index)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueTab {
    PlayingNext,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueReorderFocus {
    Handle,
    MoveUp,
    MoveDown,
}

fn focus_queue_row_control(
    list_ref: NodeRef<leptos::html::Ol>,
    entry_id: &str,
    target: QueueReorderFocus,
) {
    let Some(list_el) = list_ref.try_get_untracked().flatten() else {
        return;
    };
    let list: &web_sys::Element = list_el.as_ref();
    let preferred_attr = match target {
        QueueReorderFocus::Handle => "data-queue-handle",
        QueueReorderFocus::MoveUp => "data-queue-move-up",
        QueueReorderFocus::MoveDown => "data-queue-move-down",
    };
    let fallback_attrs: &[&str] = match target {
        QueueReorderFocus::Handle => &[],
        QueueReorderFocus::MoveUp => &["data-queue-move-down", "data-queue-handle"],
        QueueReorderFocus::MoveDown => &["data-queue-move-up", "data-queue-handle"],
    };
    let find_enabled = |attr: &str| -> Option<web_sys::HtmlElement> {
        let Ok(nodes) = list.query_selector_all(&format!("[{attr}]")) else {
            return None;
        };
        for i in 0..nodes.length() {
            if let Some(el) = nodes
                .item(i)
                .and_then(|n| n.dyn_into::<web_sys::HtmlElement>().ok())
            {
                if el.get_attribute(attr).as_deref() == Some(entry_id)
                    && el.get_attribute("disabled").is_none()
                {
                    return Some(el);
                }
            }
        }
        None
    };
    if let Some(el) =
        find_enabled(preferred_attr).or_else(|| fallback_attrs.iter().find_map(|a| find_enabled(a)))
    {
        let _ = el.focus();
    }
}

/// Playing Next & History drawer rendered inside Now Playing.
#[component]
pub fn MusicQueueDrawer(music: MusicUiContext) -> impl IntoView {
    let active_tab = RwSignal::new(QueueTab::PlayingNext);
    let announcement = RwSignal::new(String::new());
    let kb_grabbed = RwSignal::new(None::<String>);
    let drag_entry = RwSignal::new(None::<(String, usize)>);
    let drag_start_y = RwSignal::new(None::<f64>);
    let drag_moved = RwSignal::new(false);
    let drag_over_idx = RwSignal::new(None::<usize>);
    let list_ref = NodeRef::<leptos::html::Ol>::new();

    let sections = Memo::new(move |_| music.queue.with(partition_queue));
    let autoplay = Memo::new(move |_| music.queue.with(|q| q.autoplay));
    let has_history = Memo::new(move |_| sections.with(|s| !s.history.is_empty()));
    let has_up_next = Memo::new(move |_| sections.with(|s| !s.playing_next.is_empty()));
    let has_autoplay_next = Memo::new(move |_| sections.with(|s| !s.autoplay_next.is_empty()));

    let measure_row_midpoints = move || -> Vec<f64> {
        let Some(list_el) = list_ref.get_untracked() else {
            return Vec::new();
        };
        let mut mids = Vec::new();
        let mut child = list_el.first_element_child();
        while let Some(el) = child {
            let rect = el.get_bounding_client_rect();
            mids.push(rect.top() + rect.height() * 0.5);
            child = el.next_element_sibling();
        }
        mids
    };

    let move_in_playing_next =
        move |entry_id: &str, title: &str, dir: MoveDirection, focus_target: QueueReorderFocus| {
            let target =
                sections.with_untracked(|s| compute_reorder_target(&s.playing_next, entry_id, dir));
            if let Some(target_q_idx) = target {
                music.move_entry(entry_id, target_q_idx);
                let total = sections.with_untracked(|s| s.playing_next.len());
                let new_pos = sections
                    .with_untracked(|s| {
                        s.playing_next
                            .iter()
                            .position(|e| e.entry.entry_id == entry_id)
                    })
                    .map(|i| i + 1)
                    .unwrap_or(1);
                announcement.set(format!("Moved {title} to position {new_pos} of {total}."));
                focus_queue_row_control(list_ref, entry_id, focus_target);
                let eid_refocus = entry_id.to_string();
                spawn_local(async move {
                    TimeoutFuture::new(0).await;
                    focus_queue_row_control(list_ref, &eid_refocus, focus_target);
                });
            }
        };

    view! {
        <section class="mu-queue-drawer" aria-label="Playing Next queue">
            <div class="mu-sr-only" role="status" aria-live="polite" aria-atomic="true">
                {move || announcement.get()}
            </div>

            <header class="mu-queue-head">
                <div class="mu-queue-tabs" role="tablist" aria-label="Queue sections">
                    <button
                        type="button"
                        role="tab"
                        class="mu-queue-tab"
                        aria-selected=move || (active_tab.get() == QueueTab::PlayingNext).to_string()
                        data-active=move || (active_tab.get() == QueueTab::PlayingNext).to_string()
                        on:click=move |_| active_tab.set(QueueTab::PlayingNext)
                    >
                        <span>"Playing Next"</span>
                        <span class="mu-queue-tab-count">
                            {move || sections.with(|s| s.playing_next.len() + s.autoplay_next.len())}
                        </span>
                    </button>
                    <button
                        type="button"
                        role="tab"
                        class="mu-queue-tab"
                        aria-selected=move || (active_tab.get() == QueueTab::History).to_string()
                        data-active=move || (active_tab.get() == QueueTab::History).to_string()
                        on:click=move |_| active_tab.set(QueueTab::History)
                    >
                        <Icon name=IconName::History class="af-icon--sm" />
                        <span>"History"</span>
                        <span class="mu-queue-tab-count">
                            {move || sections.with(|s| s.history.len())}
                        </span>
                    </button>
                </div>
            </header>

            <div class="mu-queue-scroll">
                {move || match active_tab.get() {
                    QueueTab::History => view! {
                        <Show
                            when=move || has_history.get()
                            fallback=|| view! {
                                <div class="mu-queue-empty">
                                    <Icon name=IconName::History class="af-icon--lg" />
                                    <p class="mu-queue-empty-title">"No listening history yet"</p>
                                    <p class="mu-queue-empty-hint">"Songs you finish playing in this queue appear here."</p>
                                </div>
                            }
                        >
                            <ol class="mu-queue-list" aria-label="Recently played in queue">
                                <For
                                    each=move || sections.with(|s| s.history.clone())
                                    key=|item| item.entry.entry_id.clone()
                                    let:item
                                >
                                    {
                                        let entry_id = item.entry.entry_id.clone();
                                        let track = item.entry.track;
                                        let title = track.title.clone();
                                        let artist = track.artist_display();
                                        let play_aria = format!("Play {title} by {artist}");
                                        let dur = track.duration_ms.map(format_duration_ms);
                                        view! {
                                            <li class="mu-queue-row mu-queue-row--history">
                                                <button
                                                    type="button"
                                                    class="mu-queue-row-main"
                                                    aria-label=play_aria
                                                    on:click=move |_| music.jump_to(&entry_id)
                                                >
                                                    <MusicArtwork
                                                        art=track.art.clone()
                                                        alt=title.clone()
                                                        size=44
                                                        shape=MusicArtworkShape::Square
                                                        thumb=true
                                                    />
                                                    <span class="mu-queue-row-meta">
                                                        <span class="mu-queue-row-title-line">
                                                            <span class="mu-queue-row-title">{title}</span>
                                                            {track.explicit.then(|| view! { <ExplicitBadge /> })}
                                                        </span>
                                                        <span class="mu-queue-row-artist">{artist}</span>
                                                    </span>
                                                    {dur.map(|d| view! { <span class="mu-queue-row-dur">{d}</span> })}
                                                </button>
                                            </li>
                                        }
                                    }
                                </For>
                            </ol>
                        </Show>
                    }
                    .into_any(),
                    QueueTab::PlayingNext => view! {
                        <div class="mu-queue-section">
                            <div class="mu-queue-section-bar">
                                <button
                                    type="button"
                                    role="switch"
                                    class="mu-queue-switch-btn"
                                    aria-checked=move || autoplay.get().to_string()
                                    aria-label="Autoplay similar songs"
                                    on:click=move |_| {
                                        let next = !autoplay.get_untracked();
                                        music.set_autoplay(next);
                                        announcement.set(if next { "Autoplay on." } else { "Autoplay off." }.to_string());
                                    }
                                >
                                    <Icon name=IconName::Infinity class="af-icon--sm" />
                                    <span>"Autoplay"</span>
                                    <span
                                        class="mh-switch"
                                        class:mh-switch--on=move || autoplay.get()
                                        aria-hidden="true"
                                    >
                                        <span class="mh-switch-thumb"></span>
                                    </span>
                                </button>
                                // A room has one queue for everyone: songs are removed one at a time.
                                <Show when=move || has_up_next.get() && music.party.with(Option::is_none)>
                                    <button
                                        type="button"
                                        class="mu-np-link-btn"
                                        on:click=move |_| {
                                            music.clear_upcoming();
                                            kb_grabbed.set(None);
                                            drag_entry.set(None);
                                            drag_start_y.set(None);
                                            drag_moved.set(false);
                                            drag_over_idx.set(None);
                                            announcement.set("Cleared Playing Next.".to_string());
                                        }
                                    >
                                        <Icon name=IconName::Trash2 class="af-icon--xs" />
                                        <span>"Clear"</span>
                                    </button>
                                </Show>
                            </div>

                            <Show
                                when=move || has_up_next.get()
                                fallback=|| view! {
                                    <div class="mu-queue-empty mu-queue-empty--compact">
                                        <p class="mu-queue-empty-title">"Nothing queued next"</p>
                                        <p class="mu-queue-empty-hint">
                                            "Add songs with Play Next or Play Last from anywhere in Music."
                                        </p>
                                    </div>
                                }
                            >
                                <ol class="mu-queue-list" node_ref=list_ref aria-label="Playing Next songs">
                                    <For
                                        each=move || sections.with(|s| s.playing_next.clone())
                                        key=|item| item.entry.entry_id.clone()
                                        let:item
                                    >
                                        {
                                            let entry_id = item.entry.entry_id.clone();
                                            let eid_jump = entry_id.clone();
                                            let eid_up = entry_id.clone();
                                            let eid_down = entry_id.clone();
                                            let eid_rem = entry_id.clone();
                                            let eid_drag = entry_id.clone();
                                            let eid_drop = entry_id.clone();
                                            let eid_kb = entry_id.clone();
                                            let eid_cls = entry_id.clone();
                                            let eid_grab = entry_id.clone();
                                            let eid_pos = entry_id.clone();
                                            let eid_handle_attr = entry_id.clone();
                                            let eid_up_attr = entry_id.clone();
                                            let eid_down_attr = entry_id.clone();

                                            let track = item.entry.track;
                                            let title = track.title.clone();
                                            let title_up = title.clone();
                                            let title_down = title.clone();
                                            let title_rem = title.clone();
                                            let title_kb = title.clone();
                                            let title_drag = title.clone();
                                            let artist = track.artist_display();
                                            let play_aria = format!("Play {title} by {artist}");
                                            let drag_aria = format!(
                                                "Reorder {title}. Drag, press Space then Arrow keys, or use Alt+Arrow."
                                            );
                                            let dur = track.duration_ms.map(format_duration_ms);

                                            let sec_pos = Memo::new(move |_| {
                                                sections.with(|s| {
                                                    let pos = s
                                                        .playing_next
                                                        .iter()
                                                        .position(|e| e.entry.entry_id == eid_pos);
                                                    (pos, s.playing_next.len())
                                                })
                                            });
                                            let can_up = Memo::new(move |_| {
                                                sec_pos.get().0.is_some_and(|i| i > 0)
                                            });
                                            let can_down = Memo::new(move |_| {
                                                let (pos, len) = sec_pos.get();
                                                pos.is_some_and(|i| i + 1 < len)
                                            });
                                            let is_dragging = Memo::new(move |_| {
                                                drag_moved.get()
                                                    && drag_entry.with(|d| {
                                                        d.as_ref()
                                                            .is_some_and(|(id, _)| id == &eid_cls)
                                                    })
                                            });
                                            let is_grabbed = Memo::new(move |_| {
                                                kb_grabbed
                                                    .with(|g| g.as_deref() == Some(eid_grab.as_str()))
                                            });
                                            let is_drop_target = Memo::new(move |_| {
                                                drag_moved.get()
                                                    && sec_pos.get().0.is_some_and(|i| {
                                                        drag_over_idx.get() == Some(i)
                                                    })
                                                    && !is_dragging.get()
                                            });

                                            view! {
                                                <li
                                                    class="mu-queue-row"
                                                    data-dragging=move || is_dragging.get().to_string()
                                                    data-grabbed=move || is_grabbed.get().to_string()
                                                    data-drop-target=move || is_drop_target.get().to_string()
                                                >
                                                    <button
                                                        type="button"
                                                        class="mu-queue-row-main"
                                                        aria-label=play_aria
                                                        on:click=move |_| music.jump_to(&eid_jump)
                                                    >
                                                        <MusicArtwork
                                                            art=track.art.clone()
                                                            alt=title.clone()
                                                            size=44
                                                            shape=MusicArtworkShape::Square
                                                            thumb=true
                                                        />
                                                        <span class="mu-queue-row-meta">
                                                            <span class="mu-queue-row-title-line">
                                                                <span class="mu-queue-row-title">{title.clone()}</span>
                                                                {track.explicit.then(|| view! { <ExplicitBadge /> })}
                                                            </span>
                                                            <span class="mu-queue-row-artist">{artist}</span>
                                                        </span>
                                                        {dur.map(|d| view! { <span class="mu-queue-row-dur">{d}</span> })}
                                                    </button>

                                                    <div class="mu-queue-row-actions">
                                                        <button
                                                            type="button"
                                                            class="mu-queue-action-btn mu-queue-action-btn--reorder"
                                                            data-queue-move-up=eid_up_attr
                                                            disabled=move || !can_up.get()
                                                            aria-label=format!("Move {title_up} up")
                                                            title="Move up"
                                                            on:click=move |_| {
                                                                move_in_playing_next(
                                                                    &eid_up,
                                                                    &title_up,
                                                                    MoveDirection::Up,
                                                                    QueueReorderFocus::MoveUp,
                                                                );
                                                            }
                                                        >
                                                            <Icon name=IconName::ArrowUp class="af-icon--xs" />
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="mu-queue-action-btn mu-queue-action-btn--reorder"
                                                            data-queue-move-down=eid_down_attr
                                                            disabled=move || !can_down.get()
                                                            aria-label=format!("Move {title_down} down")
                                                            title="Move down"
                                                            on:click=move |_| {
                                                                move_in_playing_next(
                                                                    &eid_down,
                                                                    &title_down,
                                                                    MoveDirection::Down,
                                                                    QueueReorderFocus::MoveDown,
                                                                );
                                                            }
                                                        >
                                                            <Icon name=IconName::ArrowDown class="af-icon--xs" />
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="mu-queue-action-btn mu-queue-action-btn--remove"
                                                            aria-label=format!("Remove {title_rem} from queue")
                                                            title="Remove"
                                                            on:click=move |_| {
                                                                music.remove_entry(&eid_rem);
                                                                announcement.set(format!("Removed {title_rem} from queue."));
                                                            }
                                                        >
                                                            <Icon name=IconName::X class="af-icon--sm" />
                                                        </button>
                                                    </div>

                                                    <button
                                                        type="button"
                                                        class="mu-queue-drag-handle"
                                                        data-queue-handle=eid_handle_attr
                                                        aria-label=drag_aria
                                                        aria-pressed=move || is_grabbed.get().to_string()
                                                        on:pointerdown=move |ev: web_sys::PointerEvent| {
                                                            if ev.button() != 0 {
                                                                return;
                                                            }
                                                            ev.prevent_default();
                                                            if let Some(el) = ev
                                                                .current_target()
                                                                .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                                                            {
                                                                let _ = el.set_pointer_capture(ev.pointer_id());
                                                            }
                                                            let cur_idx = sec_pos.get_untracked().0.unwrap_or(0);
                                                            drag_start_y.set(Some(f64::from(ev.client_y())));
                                                            drag_moved.set(false);
                                                            drag_entry.set(Some((eid_drag.clone(), cur_idx)));
                                                            drag_over_idx.set(Some(cur_idx));
                                                        }
                                                        on:pointermove=move |ev: web_sys::PointerEvent| {
                                                            if drag_entry.with_untracked(Option::is_some) {
                                                                let y = f64::from(ev.client_y());
                                                                if drag_start_y
                                                                    .get_untracked()
                                                                    .is_some_and(|sy| (y - sy).abs() > 6.0)
                                                                {
                                                                    drag_moved.set(true);
                                                                }
                                                                if drag_moved.get_untracked() {
                                                                    let mids = measure_row_midpoints();
                                                                    if let Some(idx) = compute_drag_drop_section_index(
                                                                        y,
                                                                        &mids,
                                                                    ) {
                                                                        drag_over_idx.set(Some(idx));
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        on:pointerup=move |_| {
                                                            let moved = drag_moved.get_untracked();
                                                            if let (Some((dragged_id, _)), Some(drop_idx)) = (
                                                                drag_entry.get_untracked(),
                                                                drag_over_idx.get_untracked(),
                                                            ) {
                                                                if dragged_id == eid_drop {
                                                                    if moved {
                                                                        let target = sections.with_untracked(|s| {
                                                                            drag_target_queue_index(
                                                                                &s.playing_next,
                                                                                &dragged_id,
                                                                                drop_idx,
                                                                            )
                                                                        });
                                                                        if let Some(target_q_idx) = target {
                                                                            music.move_entry(&dragged_id, target_q_idx);
                                                                            announcement.set(format!(
                                                                                "Moved {title_drag} to position {}.",
                                                                                drop_idx + 1
                                                                            ));
                                                                        }
                                                                        kb_grabbed.set(None);
                                                                    } else {
                                                                        let already = kb_grabbed.with_untracked(|g| {
                                                                            g.as_deref() == Some(dragged_id.as_str())
                                                                        });
                                                                        if already {
                                                                            kb_grabbed.set(None);
                                                                        } else {
                                                                            kb_grabbed.set(Some(dragged_id));
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            drag_entry.set(None);
                                                            drag_start_y.set(None);
                                                            drag_moved.set(false);
                                                            drag_over_idx.set(None);
                                                        }
                                                        on:pointercancel=move |_| {
                                                            drag_entry.set(None);
                                                            drag_start_y.set(None);
                                                            drag_moved.set(false);
                                                            drag_over_idx.set(None);
                                                        }
                                                        on:keydown=move |ev: web_sys::KeyboardEvent| {
                                                            let grabbed = kb_grabbed.with_untracked(|g| {
                                                                g.as_deref() == Some(eid_kb.as_str())
                                                            });
                                                            match ev.key().as_str() {
                                                                " " | "Enter" => {
                                                                    ev.prevent_default();
                                                                    if grabbed {
                                                                        kb_grabbed.set(None);
                                                                        announcement.set(format!("Dropped {title_kb}."));
                                                                    } else {
                                                                        kb_grabbed.set(Some(eid_kb.clone()));
                                                                        announcement.set(format!(
                                                                            "Grabbed {title_kb}. Press Up or Down arrow to move, Space to drop."
                                                                        ));
                                                                    }
                                                                }
                                                                "Escape" if grabbed => {
                                                                    ev.prevent_default();
                                                                    ev.stop_propagation();
                                                                    kb_grabbed.set(None);
                                                                    announcement.set("Cancelled reorder.".to_string());
                                                                }
                                                                "ArrowUp" if grabbed || ev.alt_key() => {
                                                                    ev.prevent_default();
                                                                    move_in_playing_next(
                                                                        &eid_kb,
                                                                        &title_kb,
                                                                        MoveDirection::Up,
                                                                        QueueReorderFocus::Handle,
                                                                    );
                                                                }
                                                                "ArrowDown" if grabbed || ev.alt_key() => {
                                                                    ev.prevent_default();
                                                                    move_in_playing_next(
                                                                        &eid_kb,
                                                                        &title_kb,
                                                                        MoveDirection::Down,
                                                                        QueueReorderFocus::Handle,
                                                                    );
                                                                }
                                                                _ => {}
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::GripVertical class="af-icon--sm" />
                                                    </button>
                                                </li>
                                            }
                                        }
                                    </For>
                                </ol>
                            </Show>
                        </div>

                        <div class="mu-queue-section mu-queue-section--autoplay">
                            <Show when=move || has_autoplay_next.get()>
                                <h3 class="mu-queue-section-title">"From Autoplay"</h3>
                            </Show>

                            <Show
                                when=move || has_autoplay_next.get()
                                fallback=move || {
                                    if music.autoplay_loading.get() {
                                        view! {
                                            <div class="mu-queue-autoplay-loading" role="status" aria-live="polite">
                                                <span class="mh-spinner" aria-hidden="true"></span>
                                                <span>"Finding similar songs…"</span>
                                            </div>
                                        }
                                        .into_any()
                                    } else if autoplay.get() {
                                        view! {
                                            <p class="mu-queue-autoplay-note">
                                                "Similar songs will keep playing automatically after your queue finishes."
                                            </p>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <p class="mu-queue-autoplay-note">
                                                "Autoplay is off. Playback will stop after the last song."
                                            </p>
                                        }
                                        .into_any()
                                    }
                                }
                            >
                                <ol class="mu-queue-list" aria-label="Autoplay upcoming songs">
                                    <For
                                        each=move || sections.with(|s| s.autoplay_next.clone())
                                        key=|item| item.entry.entry_id.clone()
                                        let:item
                                    >
                                        {
                                            let eid_jump = item.entry.entry_id.clone();
                                            let eid_rem = item.entry.entry_id.clone();
                                            let track = item.entry.track;
                                            let title = track.title.clone();
                                            let title_rem = title.clone();
                                            let artist = track.artist_display();
                                            let play_aria = format!("Play {title} by {artist}");
                                            let dur = track.duration_ms.map(format_duration_ms);
                                            view! {
                                                <li class="mu-queue-row mu-queue-row--autoplay">
                                                    <button
                                                        type="button"
                                                        class="mu-queue-row-main"
                                                        aria-label=play_aria
                                                        on:click=move |_| music.jump_to(&eid_jump)
                                                    >
                                                        <MusicArtwork
                                                            art=track.art.clone()
                                                            alt=title.clone()
                                                            size=44
                                                            shape=MusicArtworkShape::Square
                                                            thumb=true
                                                        />
                                                        <span class="mu-queue-row-meta">
                                                            <span class="mu-queue-row-title-line">
                                                                <span class="mu-queue-row-title">{title}</span>
                                                                {track.explicit.then(|| view! { <ExplicitBadge /> })}
                                                            </span>
                                                            <span class="mu-queue-row-artist">{artist}</span>
                                                        </span>
                                                        {dur.map(|d| view! { <span class="mu-queue-row-dur">{d}</span> })}
                                                    </button>
                                                    <div class="mu-queue-row-actions">
                                                        <button
                                                            type="button"
                                                            class="mu-queue-action-btn mu-queue-action-btn--remove"
                                                            aria-label=format!("Remove {title_rem} from Autoplay")
                                                            title="Remove"
                                                            on:click=move |_| {
                                                                music.remove_entry(&eid_rem);
                                                                announcement.set(format!("Removed {title_rem}."));
                                                            }
                                                        >
                                                            <Icon name=IconName::X class="af-icon--sm" />
                                                        </button>
                                                    </div>
                                                </li>
                                            }
                                        }
                                    </For>
                                </ol>
                                <Show when=move || music.autoplay_loading.get()>
                                    <div class="mu-queue-autoplay-loading" role="status" aria-live="polite">
                                        <span class="mh-spinner" aria-hidden="true"></span>
                                        <span>"Finding more similar songs…"</span>
                                    </div>
                                </Show>
                            </Show>
                        </div>
                    }
                    .into_any(),
                }}
            </div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MusicAlbumRef, MusicArtistRef};

    fn entry(id: &str, title: &str, source: &str) -> MusicQueueEntry {
        MusicQueueEntry {
            entry_id: id.to_string(),
            track: MusicTrack {
                track_ref: format!("trk_{id}"),
                title: title.to_string(),
                artists: vec![MusicArtistRef {
                    id: Some("art_01".to_string()),
                    name: "The Midnight Signal".to_string(),
                }],
                album: Some(MusicAlbumRef {
                    id: Some("alb_01".to_string()),
                    name: "Frequency Atlas".to_string(),
                }),
                ..Default::default()
            },
            source: source.to_string(),
        }
    }

    #[test]
    fn partitions_history_current_playing_next_and_autoplay_accurately() {
        let state = MusicQueueState {
            items: vec![
                entry("q_1", "Intro", "album:alb_01"),
                entry("q_2", "Second", "album:alb_01"),
                entry("q_3", "Now Playing", "album:alb_01"),
                entry("q_4", "Queued Next", "play_next"),
                entry("q_5", "Album Track 4", "album:alb_01"),
                entry("q_6", "Radio Pick 1", "autoplay"),
                entry("q_7", "Radio Pick 2", "autoplay:radio"),
            ],
            current: Some(2),
            ..Default::default()
        };

        let sec = partition_queue(&state);
        // History is reversed (most recently played first).
        let hist_ids: Vec<&str> = sec
            .history
            .iter()
            .map(|i| i.entry.entry_id.as_str())
            .collect();
        assert_eq!(hist_ids, vec!["q_2", "q_1"]);
        assert_eq!(
            sec.current.as_ref().map(|c| c.entry.entry_id.as_str()),
            Some("q_3")
        );
        assert_eq!(sec.playing_from_label, "Playing from Frequency Atlas");

        let next_ids: Vec<&str> = sec
            .playing_next
            .iter()
            .map(|i| i.entry.entry_id.as_str())
            .collect();
        assert_eq!(next_ids, vec!["q_4", "q_5"]);

        let auto_ids: Vec<&str> = sec
            .autoplay_next
            .iter()
            .map(|i| i.entry.entry_id.as_str())
            .collect();
        assert_eq!(auto_ids, vec!["q_6", "q_7"]);
    }

    #[test]
    fn reorder_helpers_keep_entries_strictly_inside_playing_next_section() {
        let state = MusicQueueState {
            items: vec![
                entry("q_1", "Past", "album"),
                entry("q_2", "Current", "album"),
                entry("q_3", "Next A", "album"),
                entry("q_4", "Next B", "album"),
                entry("q_5", "Next C", "album"),
                entry("q_6", "Auto 1", "autoplay"),
            ],
            current: Some(1),
            ..Default::default()
        };
        let sec = partition_queue(&state);

        // Cannot move first Playing Next item above current track.
        assert_eq!(
            compute_reorder_target(&sec.playing_next, "q_3", MoveDirection::Up),
            None
        );
        // Moving Next A down lands on index 3 (Next B's queue index).
        assert_eq!(
            compute_reorder_target(&sec.playing_next, "q_3", MoveDirection::Down),
            Some(3)
        );
        // Moving Next C up lands on index 3; moving down stops before Autoplay.
        assert_eq!(
            compute_reorder_target(&sec.playing_next, "q_5", MoveDirection::Up),
            Some(3)
        );
        assert_eq!(
            compute_reorder_target(&sec.playing_next, "q_5", MoveDirection::Down),
            None
        );
    }

    #[test]
    fn drag_midpoint_mapping_computes_exact_queue_target() {
        let state = MusicQueueState {
            items: vec![
                entry("q_1", "Current", "album"),
                entry("q_2", "Next A", "album"),
                entry("q_3", "Next B", "album"),
                entry("q_4", "Next C", "album"),
            ],
            current: Some(0),
            ..Default::default()
        };
        let sec = partition_queue(&state);
        let mids = [120.0, 180.0, 240.0];

        assert_eq!(compute_drag_drop_section_index(90.0, &mids), Some(0));
        assert_eq!(compute_drag_drop_section_index(150.0, &mids), Some(1));
        assert_eq!(compute_drag_drop_section_index(260.0, &mids), Some(2));

        // Dragging Next A (queue_index 1) onto section index 2 -> queue_index 3.
        assert_eq!(
            drag_target_queue_index(&sec.playing_next, "q_2", 2),
            Some(3)
        );
        // Dragging onto its own slot is a no-op.
        assert_eq!(drag_target_queue_index(&sec.playing_next, "q_2", 0), None);
    }

    #[test]
    fn autoplay_source_and_playing_from_labels_follow_contract() {
        assert!(is_autoplay_source("autoplay"));
        assert!(is_autoplay_source("autoplay:radio"));
        assert!(!is_autoplay_source("auto_playlist"));
        assert!(!is_autoplay_source("album:alb_01"));

        let trk = entry("q_1", "Signal", "album:alb_01").track;
        assert_eq!(
            format_playing_from("album:alb_01", Some(&trk)),
            "Playing from Frequency Atlas"
        );
        assert_eq!(
            format_playing_from("artist:art_01", Some(&trk)),
            "Playing from The Midnight Signal"
        );
        assert_eq!(
            format_playing_from("autoplay:radio", Some(&trk)),
            "Playing from Autoplay"
        );
        assert_eq!(
            format_playing_from("playlist:pl_01", Some(&trk)),
            "Playing from Playlist"
        );
        assert_eq!(
            format_playing_from("playlist:favorites", Some(&trk)),
            "Playing from Favorites"
        );
        assert_eq!(
            format_playing_from("library:album:alb_01", Some(&trk)),
            "Playing from Frequency Atlas"
        );
        assert_eq!(
            format_playing_from("library:artist:art_01", Some(&trk)),
            "Playing from The Midnight Signal"
        );
        for (source, label) in [
            ("shelf:charts_trending", "Playing from Charts"),
            ("shelf:new_songs", "Playing from Music"),
            ("see_all:VLPL01", "Playing from Music"),
            ("mood:abc123", "Playing from Moods & Genres"),
            ("replay:2026-11", "Playing from Replay"),
            ("for-you:heavy", "Playing from Made for You"),
            ("for-you:friends", "Playing from Friends"),
            ("friends", "Playing from Friends"),
            ("party", "Playing from Listen Together"),
        ] {
            assert_eq!(format_playing_from(source, Some(&trk)), label);
        }
        assert_eq!(playing_from_playlist_id("playlist:pl_01"), Some("pl_01"));
        assert_eq!(
            playing_from_playlist_id("chat:playlist:pl_99"),
            Some("pl_99")
        );
        assert_eq!(playing_from_playlist_id("album:alb_01"), None);

        assert_eq!(
            playing_from_href("album:alb_01", Some(&trk)),
            Some("/music/album/alb_01".to_string())
        );
        assert_eq!(
            playing_from_href("library:album:alb_01", Some(&trk)),
            Some("/music/library/album/alb_01".to_string())
        );
        assert_eq!(
            playing_from_href("playlist:pl_01", Some(&trk)),
            Some("/music/playlist/pl_01".to_string())
        );
        assert_eq!(
            playing_from_href("chat:playlist:favorites", Some(&trk)),
            Some("/music/playlist/favorites".to_string())
        );
        assert_eq!(
            playing_from_href("artist:art_01", Some(&trk)),
            Some("/music/artist/art_01".to_string())
        );
        assert_eq!(
            playing_from_href("mix:chill", Some(&trk)),
            Some("/music/mix/chill".to_string())
        );
        assert_eq!(
            playing_from_href("", Some(&trk)),
            Some("/music/album/alb_01".to_string())
        );
        assert_eq!(playing_from_href("autoplay", Some(&trk)), None);
        assert_eq!(playing_from_href("play_next", Some(&trk)), None);
        assert_eq!(playing_from_href("search:top", Some(&trk)), None);
    }
}
