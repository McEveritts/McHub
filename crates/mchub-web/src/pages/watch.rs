//! `/watch/{item_id}`: full-viewport native player page.
//!
//! Query parameters:
//! - `t=<seconds>` starts at an explicit position (chat timestamps, deep links).
//! - `start=resume` skips the Resume/Start-over prompt and resumes directly (Continue Watching).

use leptos::prelude::*;
use mchub_models::is_safe_media_id;

use crate::player::ui::PlayerSurface;
use crate::player::{OpenOptions, PlayerController, StartAt};

/// Extract the item id from a `/watch/{item_id}[?query]` path.
pub fn watch_item_id(path: &str) -> Option<String> {
    let pathname = path.split(['?', '#']).next()?;
    let id = pathname.strip_prefix("/watch/")?.trim_end_matches('/');
    is_safe_media_id(id).then(|| id.to_string())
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

    let item_id = Memo::new(move |_| ctx.path.with(|path| watch_item_id(path)));

    Effect::new(move |_| {
        let Some(id) = item_id.get() else {
            controller.close();
            return;
        };
        if controller.requested_item_id.get_untracked().as_deref() == Some(id.as_str()) {
            return;
        }
        // "Back to watching" from a report returns to this entry with the position kept aside.
        let returned = ctx.take_watch_return_start(&id);
        let start = match returned {
            Some(Some(secs)) if secs >= 1 => Some(StartAt::Seconds(secs as f64)),
            Some(_) => Some(StartAt::Resume),
            None => ctx.path.with_untracked(|path| watch_start_at(path)),
        };
        controller.open(
            &id,
            OpenOptions {
                start,
                user_initiated: !ctx.nav_is_remote.get_untracked(),
                ..OpenOptions::default()
            },
        );
        // The entry still carries how it was first opened (say `?t=30` from a chat timestamp).
        // Point it, and the synced workspace route, at the reported position so a reload or a
        // following device lands there too. The item id is unchanged, so the player stays open.
        if let Some(position_secs) = returned {
            ctx.replace_path(&crate::watch_return_path(&id, position_secs));
        }
    });

    on_cleanup(move || controller.close());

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

    #[test]
    fn parses_watch_paths() {
        assert_eq!(watch_item_id("/watch/abc123"), Some("abc123".into()));
        assert_eq!(watch_item_id("/watch/abc123/?t=5"), Some("abc123".into()));
        assert_eq!(watch_item_id("/watch/"), None);
        assert_eq!(watch_item_id("/watch/../etc"), None);
        assert_eq!(watch_item_id("/home"), None);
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
}
