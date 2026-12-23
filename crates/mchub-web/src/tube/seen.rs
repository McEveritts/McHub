//! Which suggested cards were actually on screen.
//!
//! Passing a suggestion over is a weak hint about taste, so it only counts when at least half
//! the card was visible for a second. Cards report themselves through one shared
//! `IntersectionObserver`; sightings are sent in batches, and with a beacon when the page goes
//! away. Nothing is sent while learning is off or history is paused.

use std::collections::HashMap;

/// How long a card must stay visible to count as seen.
const SEEN_AFTER_MS: f64 = 1_000.0;
/// Seeing the same video again within this time is not reported again. However long a card
/// stays on screen, that is one sighting: an open tab must not add up to disinterest.
const REPORT_AGAIN_MS: f64 = 30.0 * 60_000.0;

/// Pure bookkeeping behind the observer.
#[derive(Debug, Default)]
pub struct Sightings {
    /// Visible cards and when they came into view.
    visible: HashMap<String, f64>,
    pending: Vec<String>,
    reported: HashMap<String, f64>,
}

impl Sightings {
    pub fn enter(&mut self, video_id: &str, now: f64) {
        self.visible.entry(video_id.to_string()).or_insert(now);
    }

    pub fn leave(&mut self, video_id: &str, now: f64) {
        if let Some(since) = self.visible.remove(video_id) {
            self.note(video_id, since, now);
        }
    }

    fn note(&mut self, video_id: &str, since: f64, now: f64) {
        let recent = self
            .reported
            .get(video_id)
            .is_some_and(|at| *at >= since || now - at < REPORT_AGAIN_MS);
        if now - since >= SEEN_AFTER_MS && !recent {
            self.reported.insert(video_id.to_string(), now);
            self.pending.push(video_id.to_string());
        }
    }

    /// Videos seen since the last call, including those still on screen. At most `limit`; the
    /// rest wait for the next call.
    pub fn take(&mut self, now: f64, limit: usize) -> Vec<String> {
        let visible: Vec<(String, f64)> = self
            .visible
            .iter()
            .map(|(id, since)| (id.clone(), *since))
            .collect();
        for (id, since) in visible {
            self.note(&id, since, now);
        }
        let count = self.pending.len().min(limit);
        self.pending.drain(..count).collect()
    }

    /// Drops what has not been sent.
    pub fn discard(&mut self) {
        self.pending.clear();
    }

    pub fn is_idle(&self) -> bool {
        self.visible.is_empty() && self.pending.is_empty()
    }
}

#[cfg(target_arch = "wasm32")]
mod live {
    use super::Sightings;
    use crate::api::api_post;
    use crate::tube::bridge;
    use crate::tube::state::{TubeUiContext, SIGNALS_ENDPOINT};
    use gloo_timers::callback::Interval;
    use mchub_models::{
        TubeSignal, TubeSignalKind, TubeSignalsRequest, TUBE_MAX_SIGNALS_PER_BATCH,
    };
    use std::cell::RefCell;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::spawn_local;
    use web_sys::{
        Element, IntersectionObserver, IntersectionObserverEntry, IntersectionObserverInit,
    };

    const SEND_EVERY_MS: u32 = 10_000;
    const VISIBLE_SHARE: f64 = 0.5;

    struct Watcher {
        observer: IntersectionObserver,
        _callback: Closure<dyn FnMut(js_sys::Array)>,
        timer: Option<Interval>,
        sightings: Sightings,
        tube: TubeUiContext,
    }

    thread_local! {
        static WATCHER: RefCell<Option<Watcher>> = const { RefCell::new(None) };
    }

    fn on_change(entries: &js_sys::Array) {
        let now = js_sys::Date::now();
        WATCHER.with_borrow_mut(|watcher| {
            let Some(watcher) = watcher else { return };
            for entry in entries.iter() {
                let entry: IntersectionObserverEntry = entry.unchecked_into();
                let Some(id) = entry.target().get_attribute("data-video-id") else {
                    continue;
                };
                if entry.is_intersecting() && entry.intersection_ratio() >= VISIBLE_SHARE {
                    watcher.sightings.enter(&id, now);
                } else {
                    watcher.sightings.leave(&id, now);
                }
            }
            if watcher.timer.is_none() && !watcher.sightings.is_idle() {
                watcher.timer = Some(Interval::new(SEND_EVERY_MS, || send(false)));
            }
        });
    }

    fn new_watcher(tube: TubeUiContext) -> Option<Watcher> {
        let callback = Closure::<dyn FnMut(js_sys::Array)>::new(|e: js_sys::Array| on_change(&e));
        let options = IntersectionObserverInit::new();
        options.set_threshold(&VISIBLE_SHARE.into());
        let observer =
            IntersectionObserver::new_with_options(callback.as_ref().unchecked_ref(), &options)
                .ok()?;
        Some(Watcher {
            observer,
            _callback: callback,
            timer: None,
            sightings: Sightings::default(),
            tube,
        })
    }

    pub fn watch(tube: TubeUiContext, card: &Element) {
        WATCHER.with_borrow_mut(|watcher| {
            if watcher.is_none() {
                *watcher = new_watcher(tube);
            }
            if let Some(watcher) = watcher {
                watcher.tube = tube;
                watcher.observer.observe(card);
            }
        });
    }

    pub fn unwatch(card: &Element) {
        WATCHER.with_borrow_mut(|watcher| {
            let Some(watcher) = watcher else { return };
            watcher.observer.unobserve(card);
            if let Some(id) = card.get_attribute("data-video-id") {
                watcher.sightings.leave(&id, js_sys::Date::now());
            }
        });
    }

    pub fn send(leaving: bool) {
        let ids = WATCHER.with_borrow_mut(|watcher| {
            let watcher = watcher.as_mut()?;
            let ids = watcher
                .sightings
                .take(js_sys::Date::now(), TUBE_MAX_SIGNALS_PER_BATCH);
            if watcher.sightings.is_idle() {
                watcher.timer = None;
            }
            if !watcher.tube.is_learning() {
                watcher.sightings.discard();
                return None;
            }
            Some(ids)
        });
        let Some(ids) = ids.filter(|ids| !ids.is_empty()) else {
            return;
        };
        let request = TubeSignalsRequest {
            signals: ids
                .into_iter()
                .map(|video_id| TubeSignal {
                    video_id,
                    kind: TubeSignalKind::Shown,
                })
                .collect(),
        };
        if leaving {
            if let Ok(json) = serde_json::to_string(&request) {
                bridge::send_beacon_text(SIGNALS_ENDPOINT, &json);
            }
            return;
        }
        spawn_local(async move {
            // A lost batch only costs a few weak hints.
            let _ = api_post::<_, serde_json::Value>(SIGNALS_ENDPOINT, &request).await;
        });
    }
}

#[cfg(target_arch = "wasm32")]
pub use live::{send, unwatch, watch};

#[cfg(not(target_arch = "wasm32"))]
pub fn watch(_tube: crate::tube::state::TubeUiContext, _card: &web_sys::Element) {}

#[cfg(not(target_arch = "wasm32"))]
pub fn unwatch(_card: &web_sys::Element) {}

#[cfg(not(target_arch = "wasm32"))]
pub fn send(_leaving: bool) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_cards_that_stayed_count() {
        let mut s = Sightings::default();
        s.enter("fast", 0.0);
        s.enter("slow", 0.0);
        s.leave("fast", 400.0);
        s.leave("slow", 1_500.0);
        s.enter("still", 1_000.0);
        assert_eq!(s.take(1_600.0, 100), vec!["slow".to_string()]);
        assert_eq!(s.take(2_100.0, 100), vec!["still".to_string()]);
        assert!(s.take(9_000.0, 100).is_empty(), "reported once");
        assert!(!s.is_idle());
        s.leave("still", 9_500.0);
        assert!(s.is_idle());
    }

    #[test]
    fn a_later_visit_counts_again() {
        let mut s = Sightings::default();
        s.enter("a", 0.0);
        assert_eq!(s.take(2_000.0, 100).len(), 1);
        s.leave("a", 3_000.0);
        s.enter("a", 10_000.0);
        assert!(s.take(20_000.0, 100).is_empty());
        s.leave("a", 21_000.0);
        let later = REPORT_AGAIN_MS + 30_000.0;
        s.enter("a", later);
        assert_eq!(s.take(later + 1_000.0, 100).len(), 1);
    }

    #[test]
    fn a_card_left_on_screen_for_hours_counts_once() {
        let mut s = Sightings::default();
        s.enter("a", 0.0);
        let sent: usize = (1..1_000)
            .map(|n| s.take(f64::from(n) * 15_000.0, 100).len())
            .sum();
        assert_eq!(sent, 1);
    }

    #[test]
    fn batches_are_limited_and_discardable() {
        let mut s = Sightings::default();
        for n in 0..5 {
            s.enter(&format!("v{n}"), 0.0);
            s.leave(&format!("v{n}"), 2_000.0);
        }
        assert_eq!(s.take(2_000.0, 3).len(), 3);
        assert_eq!(s.take(2_000.0, 3).len(), 2);
        s.enter("x", 3_000.0);
        s.leave("x", 5_000.0);
        s.discard();
        assert!(s.take(6_000.0, 3).is_empty());
    }
}
