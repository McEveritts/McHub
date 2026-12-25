//! `/watch/{item_id}`: full-viewport native player page.
//!
//! Query parameters:
//! - `t=<seconds>` starts at an explicit position (chat timestamps, deep links).
//! - `start=resume` skips the Resume/Start-over prompt and resumes directly (Continue Watching).

use std::cell::RefCell;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{is_safe_media_id, PlayerItemResponse, MAX_ACTIVITY_SUMMARY_CHARS};
use wasm_bindgen_futures::spawn_local;

use crate::player::ui::PlayerSurface;
use crate::player::{OpenOptions, PlayerController, StartAt};

const WATCH_SUMMARY_SYNC_DEBOUNCE_MS: u32 = 250;

/// Extract the item id from a `/watch/{item_id}[?query]` path.
pub fn watch_item_id(path: &str) -> Option<String> {
    let pathname = path.split(['?', '#']).next()?;
    let id = pathname.strip_prefix("/watch/")?.trim_end_matches('/');
    is_safe_media_id(id).then(|| id.to_string())
}

/// Canonical `/watch/{id}` sync path (strips ephemeral `?t=` / `?start=resume` query params).
pub fn canonical_watch_path(item_id: &str) -> Option<String> {
    let trimmed = item_id.trim();
    is_safe_media_id(trimmed).then(|| format!("/watch/{trimmed}"))
}

fn sanitize_title_piece(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Format a sanitized, length-bounded `last_activity_summary` for active playback
/// (e.g., `"Watching · Dune: Part Two"`, `"Watching · Severance · S02E04 · Woe's Hollow"`,
/// or `"Watching · BBC One · Evening News"`), falling back to `"Watching"` when empty.
pub fn format_watch_activity_summary(resp: &PlayerItemResponse) -> String {
    let label = if let Some(live) = resp.live.as_ref() {
        let channel = sanitize_title_piece(&live.channel_name);
        let fallback_title = sanitize_title_piece(&resp.item.title);
        let base = if channel.is_empty() {
            fallback_title
        } else {
            channel
        };
        let program = live
            .program_title
            .as_deref()
            .map(sanitize_title_piece)
            .filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case(&base));
        match (base.is_empty(), program) {
            (false, Some(p)) => format!("{base} · {p}"),
            (false, None) => base,
            (true, Some(p)) => p,
            (true, None) => String::new(),
        }
    } else {
        let title = sanitize_title_piece(&resp.item.title);
        let series = resp
            .item
            .series_name
            .as_deref()
            .map(sanitize_title_piece)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(&title));
        match series {
            Some(series_name) => match (resp.item.season_number, resp.item.episode_number) {
                (Some(s), Some(e)) => {
                    if title.is_empty() {
                        format!("{series_name} · S{s:02}E{e:02}")
                    } else {
                        format!("{series_name} · S{s:02}E{e:02} · {title}")
                    }
                }
                _ if !title.is_empty() => format!("{series_name} · {title}"),
                _ => series_name,
            },
            None => title,
        }
    };

    if label.is_empty() {
        return "Watching".to_string();
    }

    let full = format!("Watching · {label}");
    if full.chars().count() <= MAX_ACTIVITY_SUMMARY_CHARS {
        return full;
    }
    let truncated: String = full
        .chars()
        .take(MAX_ACTIVITY_SUMMARY_CHARS.saturating_sub(1))
        .collect();
    let trimmed = truncated.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '·' | '-'));
    format!("{trimmed}…")
}

/// Deduplicates watch activity summary sync updates by `(canonical_path, summary)` so seeks,
/// `?t=` query updates, and unchanged periodic live-TV metadata ticks never cause PATCH storms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WatchActivitySyncTracker {
    last_synced: Option<(String, String)>,
}

impl WatchActivitySyncTracker {
    pub(crate) fn plan_update(
        &mut self,
        fallback_item_id: Option<&str>,
        resp: &PlayerItemResponse,
    ) -> Option<(String, String)> {
        let item_id = if resp.item.id.trim().is_empty() {
            fallback_item_id?
        } else {
            resp.item.id.as_str()
        };
        let path = canonical_watch_path(item_id)?;
        let summary = format_watch_activity_summary(resp);
        if summary == "Watching" {
            return None;
        }
        let next = (path, summary);
        if self.last_synced.as_ref() == Some(&next) {
            return None;
        }
        self.last_synced = Some(next.clone());
        Some(next)
    }

    #[cfg(test)]
    pub(crate) fn last_synced(&self) -> Option<(&str, &str)> {
        self.last_synced
            .as_ref()
            .map(|(path, summary)| (path.as_str(), summary.as_str()))
    }
}

/// Parse the optional `t=<seconds>` start position.
pub fn watch_start_secs(path: &str) -> Option<f64> {
    let query = path.split_once('?')?.1.split('#').next()?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "t")
        .and_then(|(_, value)| value.parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs >= 0.0)
}

/// Parse the optional start intent from `/watch/{id}?...`.
/// Explicit `t=<seconds>` takes precedence over `start=resume`.
pub fn watch_start_at(path: &str) -> Option<StartAt> {
    if let Some(secs) = watch_start_secs(path) {
        return Some(StartAt::Seconds(secs));
    }
    let query = path.split_once('?')?.1.split('#').next()?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "start")
        .and_then(|(_, value)| {
            value
                .eq_ignore_ascii_case("resume")
                .then_some(StartAt::Resume)
        })
}

#[component]
pub fn WatchPage() -> impl IntoView {
    let ctx = crate::app();
    let controller = PlayerController::new();
    provide_context(controller);
    provide_context(crate::player::syncplay::SyncPlayUiHandle::new());
    let arbiter_guard = StoredValue::new_local(Some(
        crate::playback_arbiter::playback_arbiter()
            .register(crate::playback_arbiter::PlayerSource::Jellyfin, move || {
                controller.pause()
            }),
    ));

    let item_id = Memo::new(move |_| ctx.path.with(|path| watch_item_id(path)));
    let activity_tracker =
        StoredValue::new_local(RefCell::new(WatchActivitySyncTracker::default()));
    let activity_sync_seq = RwSignal::new(0u64);

    Effect::new(move |_| {
        let Some(id) = item_id.get() else {
            controller.close();
            return;
        };
        if controller.requested_item_id.get_untracked().as_deref() == Some(id.as_str()) {
            return;
        }
        controller.open(
            &id,
            OpenOptions {
                start: ctx.path.with_untracked(|path| watch_start_at(path)),
                user_initiated: !ctx.nav_is_remote.get_untracked(),
                ..OpenOptions::default()
            },
        );
    });

    // Publish rich `Watching · <Title>` activity summaries to workspace sync, deduped by
    // canonical `/watch/{id}` + summary and debounced so rapid zapping, seeks, `?t=` query
    // changes, and unchanged live-TV metadata polls never trigger PATCH storms.
    Effect::new(move |_| {
        let planned = controller.item.with(|opt| {
            let resp = opt.as_ref()?;
            let fallback_id = ctx.path.with_untracked(|p| watch_item_id(p));
            activity_tracker
                .try_with_value(|tracker| {
                    tracker
                        .borrow_mut()
                        .plan_update(fallback_id.as_deref(), resp)
                })
                .flatten()
        });
        let Some((sync_path, summary)) = planned else {
            return;
        };
        let expected_id = watch_item_id(&sync_path);
        let seq = activity_sync_seq.get_untracked().wrapping_add(1);
        activity_sync_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(WATCH_SUMMARY_SYNC_DEBOUNCE_MS).await;
            if activity_sync_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if ctx.route.try_get_untracked() != Some(crate::Route::Watch) {
                return;
            }
            let current_id = ctx.path.try_with_untracked(|p| watch_item_id(p)).flatten();
            if expected_id.is_some() && current_id != expected_id {
                return;
            }
            let _ = ctx.workspace_state.try_update(|ws| {
                ws.last_path = sync_path.clone();
                ws.last_activity_summary = summary.clone();
            });
            let mut patch = ctx.new_workspace_patch();
            patch.last_path = Some(sync_path);
            patch.last_activity_summary = Some(summary);
            ctx.push_workspace_patch(patch);
        });
    });

    // Live-apply portable player preferences synced from another device while playing,
    // preserving this device's hardware-local volume/mute/quality/aspect settings. The memo
    // ignores workspace updates that leave the prefs unchanged (route, search, filters).
    let synced_player_prefs = Memo::new(move |_| ctx.workspace_state.with(|ws| ws.player_prefs));
    Effect::new(move |_| {
        if let Some(prefs) = synced_player_prefs.get() {
            if !ctx.has_pending_player_prefs() && !crate::player::has_pending_player_prefs_sync() {
                controller.apply_synced_prefs(prefs);
            }
        }
    });

    on_cleanup(move || {
        arbiter_guard.set_value(None);
        let _ = activity_sync_seq.try_update(|s| *s = s.wrapping_add(1));
        controller.close();
    });

    view! {
        <Show
            when=move || item_id.get().is_some()
            fallback=move || {
                view! {
                    <div class="mh-player mh-player-invalid">
                        <div class="mh-player-card">
                            <h1 class="mh-player-card-title">"Nothing to play"</h1>
                            <p class="mh-player-card-detail">
                                "This link doesn't point to a valid video. Pick something from Home to start watching."
                            </p>
                            <div class="mh-player-card-actions">
                                <button
                                    type="button"
                                    class="mh-player-cta-primary"
                                    on:click=move |_| ctx.navigate("/")
                                >
                                    "Back to Home"
                                </button>
                            </div>
                        </div>
                    </div>
                }
            }
        >
            <PlayerSurface controller=controller />
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MediaKind, PlayerItem, PlayerLiveInfo};

    #[test]
    fn parses_watch_paths() {
        assert_eq!(watch_item_id("/watch/abc123"), Some("abc123".into()));
        assert_eq!(watch_item_id("/watch/abc123/?t=5"), Some("abc123".into()));
        assert_eq!(watch_item_id("/watch/"), None);
        assert_eq!(watch_item_id("/watch/../etc"), None);
        assert_eq!(watch_item_id("/home"), None);
        assert_eq!(canonical_watch_path("abc123"), Some("/watch/abc123".into()));
        assert_eq!(canonical_watch_path("../etc"), None);
        assert_eq!(watch_start_secs("/watch/abc?t=90.5"), Some(90.5));
        assert_eq!(watch_start_secs("/watch/abc?x=1&t=-3"), None);
        assert_eq!(watch_start_secs("/watch/abc"), None);
        assert_eq!(
            watch_start_at("/watch/abc?start=resume"),
            Some(StartAt::Resume)
        );
        assert_eq!(
            watch_start_at("/watch/abc?foo=1&start=resume#top"),
            Some(StartAt::Resume)
        );
        assert_eq!(
            watch_start_at("/watch/abc?start=resume&t=42.5"),
            Some(StartAt::Seconds(42.5))
        );
        assert_eq!(watch_start_at("/watch/abc?start=other"), None);
        assert_eq!(watch_start_at("/watch/abc"), None);
    }

    #[test]
    fn formats_and_bounds_watch_activity_summaries() {
        let movie = PlayerItemResponse {
            item: PlayerItem {
                id: "mov-1".into(),
                title: "  Dune:\r\nPart\tTwo\x00 ".into(),
                kind: MediaKind::Movie,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            format_watch_activity_summary(&movie),
            "Watching · Dune: Part Two"
        );

        let episode = PlayerItemResponse {
            item: PlayerItem {
                id: "ep-4".into(),
                title: "Woe's Hollow".into(),
                kind: MediaKind::Episode,
                series_name: Some("Severance".into()),
                season_number: Some(2),
                episode_number: Some(4),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            format_watch_activity_summary(&episode),
            "Watching · Severance · S02E04 · Woe's Hollow"
        );

        let live = PlayerItemResponse {
            item: PlayerItem {
                id: "ch-1".into(),
                title: "BBC One".into(),
                kind: MediaKind::LiveTv,
                ..Default::default()
            },
            live: Some(PlayerLiveInfo {
                channel_id: "ch-1".into(),
                channel_name: "BBC One".into(),
                program_title: Some("Evening News".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            format_watch_activity_summary(&live),
            "Watching · BBC One · Evening News"
        );

        let empty = PlayerItemResponse {
            item: PlayerItem {
                id: "empty-1".into(),
                title: " \r\n\t\x00 ".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(format_watch_activity_summary(&empty), "Watching");

        let huge = PlayerItemResponse {
            item: PlayerItem {
                id: "huge-1".into(),
                title: "X".repeat(250),
                ..Default::default()
            },
            ..Default::default()
        };
        let bounded = format_watch_activity_summary(&huge);
        assert!(bounded.starts_with("Watching · "));
        assert!(bounded.ends_with('…'));
        assert!(bounded.chars().count() <= MAX_ACTIVITY_SUMMARY_CHARS);
    }

    #[test]
    fn activity_tracker_dedupes_repeated_ticks_and_seeks_while_emitting_real_changes() {
        let mut tracker = WatchActivitySyncTracker::default();

        let ep1 = PlayerItemResponse {
            item: PlayerItem {
                id: "ep-1".into(),
                title: "Pilot".into(),
                kind: MediaKind::Episode,
                series_name: Some("Harbor Lights".into()),
                season_number: Some(1),
                episode_number: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };

        // First metadata load emits once.
        let first = tracker.plan_update(Some("ep-1"), &ep1);
        assert_eq!(
            first,
            Some((
                "/watch/ep-1".to_string(),
                "Watching · Harbor Lights · S01E01 · Pilot".to_string()
            ))
        );

        // Repeated metadata ticks / seeks / `?t=` updates for the same item produce zero patches.
        for _ in 0..5 {
            assert_eq!(tracker.plan_update(Some("ep-1"), &ep1), None);
        }

        // Switching to episode 2 emits once with the new path + title.
        let ep2 = PlayerItemResponse {
            item: PlayerItem {
                id: "ep-2".into(),
                title: "Fog Signals".into(),
                kind: MediaKind::Episode,
                series_name: Some("Harbor Lights".into()),
                season_number: Some(1),
                episode_number: Some(2),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            tracker.plan_update(Some("ep-2"), &ep2),
            Some((
                "/watch/ep-2".to_string(),
                "Watching · Harbor Lights · S01E02 · Fog Signals".to_string()
            ))
        );
        assert_eq!(tracker.plan_update(Some("ep-2"), &ep2), None);

        // Live TV programme change on the same channel emits once when title actually changes.
        let mut live = PlayerItemResponse {
            item: PlayerItem {
                id: "ch-1".into(),
                title: "BBC One".into(),
                kind: MediaKind::LiveTv,
                ..Default::default()
            },
            live: Some(PlayerLiveInfo {
                channel_id: "ch-1".into(),
                channel_name: "BBC One".into(),
                program_title: Some("Evening News".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            tracker.plan_update(Some("ch-1"), &live),
            Some((
                "/watch/ch-1".to_string(),
                "Watching · BBC One · Evening News".to_string()
            ))
        );
        // Same programme on next 60s poll -> no patch!
        assert_eq!(tracker.plan_update(Some("ch-1"), &live), None);
        // Next programme starts -> emits once!
        live.live.as_mut().unwrap().program_title = Some("Match of the Day".into());
        assert_eq!(
            tracker.plan_update(Some("ch-1"), &live),
            Some((
                "/watch/ch-1".to_string(),
                "Watching · BBC One · Match of the Day".to_string()
            ))
        );
        assert_eq!(
            tracker.last_synced(),
            Some(("/watch/ch-1", "Watching · BBC One · Match of the Day"))
        );

        // Unsafe item id is rejected.
        let bad = PlayerItemResponse {
            item: PlayerItem {
                id: "../evil".into(),
                title: "Evil".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(tracker.plan_update(None, &bad), None);
    }
}
