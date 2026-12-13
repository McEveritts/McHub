//! Play on TV: server-proxied Jellyfin session remote control button and sheet.

mod sheet;

use std::cell::Cell;

use leptos::prelude::*;
use mchub_models::{ticks_to_secs, RemoteSessionTarget, TICKS_PER_SECOND};

use crate::icons::{Icon, IconName};

use self::sheet::RemoteSheet;

thread_local! {
    static OPEN_REMOTE_DIALOGS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn inc_open_dialogs() {
    OPEN_REMOTE_DIALOGS.with(|c| c.set(c.get().saturating_add(1)));
}

pub(super) fn dec_open_dialogs() {
    OPEN_REMOTE_DIALOGS.with(|c| c.set(c.get().saturating_sub(1)));
}

/// True while any "Play on TV" modal sheet is currently open.
/// Used by the native player to pause keyboard shortcuts while the dialog has focus.
pub(crate) fn is_remote_dialog_open() -> bool {
    OPEN_REMOTE_DIALOGS.with(|c| c.get() > 0)
}

/// Compute a clamped non-negative seek target in Jellyfin ticks.
pub(crate) fn compute_seek_target_ticks(
    position_ticks: i64,
    delta_secs: i64,
    runtime_ticks: Option<i64>,
) -> i64 {
    let delta = delta_secs.saturating_mul(TICKS_PER_SECOND);
    let raw = position_ticks.saturating_add(delta).max(0);
    match runtime_ticks.filter(|rt| *rt > 0) {
        Some(rt) => raw.min(rt),
        None => raw,
    }
}

/// Compute playback completion percentage (`0.0..=100.0`) from ticks.
pub(crate) fn compute_progress_pct(position_ticks: i64, runtime_ticks: Option<i64>) -> Option<f64> {
    let rt = runtime_ticks.filter(|r| *r > 0)?;
    let pos = position_ticks.max(0) as f64;
    let pct = (pos / rt as f64) * 100.0;
    pct.is_finite().then(|| pct.clamp(0.0, 100.0))
}

/// Format Jellyfin ticks as `M:SS` or `H:MM:SS`.
pub(crate) fn format_ticks_clock(ticks: i64) -> String {
    let secs = ticks_to_secs(ticks);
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

/// Merge an updated session snapshot into the cached target list without losing ordering.
pub(crate) fn merge_session_update(
    sessions: &mut Vec<RemoteSessionTarget>,
    updated: RemoteSessionTarget,
) {
    if let Some(existing) = sessions
        .iter_mut()
        .find(|s| s.session_id == updated.session_id)
    {
        *existing = updated;
    } else {
        sessions.push(updated);
    }
}

/// Preserve the user's selected session if it is still online; otherwise auto-select the first
/// TV currently playing media so mini remote controls are immediately ready.
pub(crate) fn pick_active_session_id(
    sessions: &[RemoteSessionTarget],
    current: Option<&str>,
) -> Option<String> {
    if let Some(cur) = current {
        if sessions.iter().any(|s| s.session_id == cur) {
            return Some(cur.to_string());
        }
    }
    sessions
        .iter()
        .find(|s| s.now_playing.is_some())
        .map(|s| s.session_id.clone())
}

/// Reusable "Play on TV" trigger button + modal remote control sheet used on both
/// Title Detail (`/library/title/{id}`) and inside the native player (`/watch/{id}`).
#[component]
pub fn PlayOnTvButton(
    #[prop(into)] item_id: Signal<String>,
    #[prop(optional, into)] start_ticks: Signal<Option<i64>>,
    #[prop(optional, into)] item_title: Signal<Option<String>>,
    #[prop(optional)] compact: bool,
    #[prop(optional, into)] class: String,
    #[prop(optional)] on_before_handoff: Option<Callback<()>>,
    #[prop(optional)] on_after_handoff: Option<Callback<()>>,
) -> impl IntoView {
    let open = RwSignal::new(false);

    let btn_class = if class.is_empty() {
        if compact {
            "af-v2-icon-btn mh-remote-trigger".to_string()
        } else {
            "af-v2-btn mh-remote-trigger".to_string()
        }
    } else {
        class
    };

    view! {
        <button
            type="button"
            class=btn_class
            aria-label="Play on TV"
            aria-haspopup="dialog"
            aria-expanded=move || open.get().to_string()
            title="Play on TV"
            on:click=move |_| open.set(true)
        >
            <Icon name=IconName::Cast class="af-icon--sm" />
            {(!compact).then(|| view! { <span class="mh-remote-trigger-label">"Play on TV"</span> })}
        </button>

        <RemoteSheet
            open=open
            item_id=item_id
            start_ticks=start_ticks
            item_title=item_title
            on_before_handoff=on_before_handoff
            on_after_handoff=on_after_handoff
        />
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::RemoteNowPlaying;

    #[test]
    fn seek_target_clamps_to_zero_and_runtime() {
        let rt = Some(100 * TICKS_PER_SECOND);
        assert_eq!(compute_seek_target_ticks(5 * TICKS_PER_SECOND, -15, rt), 0);
        assert_eq!(
            compute_seek_target_ticks(40 * TICKS_PER_SECOND, 15, rt),
            55 * TICKS_PER_SECOND
        );
        assert_eq!(
            compute_seek_target_ticks(95 * TICKS_PER_SECOND, 15, rt),
            100 * TICKS_PER_SECOND
        );
        assert_eq!(
            compute_seek_target_ticks(95 * TICKS_PER_SECOND, 15, None),
            110 * TICKS_PER_SECOND
        );
    }

    #[test]
    fn progress_pct_and_clock_format_cleanly() {
        assert_eq!(
            compute_progress_pct(30 * TICKS_PER_SECOND, Some(120 * TICKS_PER_SECOND)),
            Some(25.0)
        );
        assert_eq!(compute_progress_pct(10, Some(0)), None);
        assert_eq!(format_ticks_clock(0), "0:00");
        assert_eq!(format_ticks_clock(75 * TICKS_PER_SECOND), "1:15");
        assert_eq!(format_ticks_clock(3665 * TICKS_PER_SECOND), "1:01:05");
    }

    #[test]
    fn active_session_selection_prefers_current_then_now_playing() {
        let idle = RemoteSessionTarget {
            session_id: "tv-1".into(),
            device_name: "Bedroom TV".into(),
            client_name: "Jellyfin TV".into(),
            ..Default::default()
        };
        let playing = RemoteSessionTarget {
            session_id: "tv-2".into(),
            device_name: "Living Room TV".into(),
            client_name: "Android TV".into(),
            now_playing: Some(RemoteNowPlaying {
                title: "Dune".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let list = vec![idle.clone(), playing.clone()];

        assert_eq!(
            pick_active_session_id(&list, Some("tv-1")),
            Some("tv-1".into())
        );
        assert_eq!(
            pick_active_session_id(&list, Some("gone")),
            Some("tv-2".into())
        );
        assert_eq!(pick_active_session_id(&[idle], None), None);
    }
}
