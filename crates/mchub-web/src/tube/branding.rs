//! Community titles and thumbnails the server was still looking up when it sent a list.
//!
//! The list is drawn at once with the original titles. The cards marked `branding_pending` then
//! ask together, in one request, and change in place when the answer arrives.

use crate::api::{api_get, encode_uri_component};
use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{TubeBranding, TubeBrandingResponse};
use std::collections::{HashMap, HashSet};
use wasm_bindgen_futures::spawn_local;

/// Long enough for every card of a list to join the request.
const ASK_AFTER_MS: u32 = 30;
/// The server's limit per request.
const MAX_PER_REQUEST: usize = 64;

/// Which videos still have to be asked for. Each one is asked for once at a time.
#[derive(Debug, Default)]
pub struct Waiting {
    asked: HashSet<String>,
    next: Vec<String>,
}

impl Waiting {
    /// False when this video was asked for before.
    pub fn add(&mut self, video_id: &str) -> bool {
        let new = self.asked.insert(video_id.to_string());
        if new {
            self.next.push(video_id.to_string());
        }
        new
    }

    /// The videos for the next request, in the order of the list.
    pub fn take(&mut self) -> Vec<String> {
        let count = self.next.len().min(MAX_PER_REQUEST);
        self.next.drain(..count).collect()
    }

    /// Nothing came back for these, so a later list may ask again.
    pub fn forget(&mut self, video_ids: &[String]) {
        for id in video_ids {
            self.asked.remove(id);
        }
    }
}

/// Provided by the YouTube page to its cards.
#[derive(Clone, Copy)]
pub struct LateBranding {
    known: RwSignal<HashMap<String, TubeBranding>>,
    waiting: StoredValue<Waiting>,
    timer: StoredValue<Option<Timeout>, LocalStorage>,
}

impl LateBranding {
    pub fn new() -> Self {
        Self {
            known: RwSignal::new(HashMap::new()),
            waiting: StoredValue::new(Waiting::default()),
            timer: StoredValue::new_local(None),
        }
    }

    pub fn ask(&self, video_id: &str) {
        let new = self
            .waiting
            .try_update_value(|waiting| waiting.add(video_id));
        if new == Some(true) && self.timer.with_value(Option::is_none) {
            self.send_soon();
        }
    }

    fn send_soon(self) {
        let timer = Timeout::new(ASK_AFTER_MS, move || self.send());
        self.timer.set_value(Some(timer));
    }

    fn send(self) {
        let ids = self.waiting.try_update_value(Waiting::take);
        let Some(ids) = ids.filter(|ids| !ids.is_empty()) else {
            let _ = self.timer.try_set_value(None);
            return;
        };
        self.send_soon();
        spawn_local(async move {
            let path = format!(
                "/api/hub/tube/branding?ids={}",
                encode_uri_component(&ids.join(","))
            );
            // Without an answer the cards keep their original titles.
            let found = api_get::<TubeBrandingResponse>(&path).await;
            let found = found.map(|f| f.items).unwrap_or_default();
            let _ = self
                .waiting
                .try_update_value(|waiting| waiting.forget(&ids));
            if !found.is_empty() {
                let found = found.into_iter().map(|b| (b.video_id.clone(), b));
                let _ = self.known.try_update(|known| known.extend(found));
            }
        });
    }

    /// What has arrived for `video_id` so far (tracked).
    pub fn get(&self, video_id: &str) -> Option<TubeBranding> {
        self.known.with(|known| known.get(video_id).cloned())
    }
}

impl Default for LateBranding {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_video_is_asked_for_once_and_in_batches() {
        let mut waiting = Waiting::default();
        for n in 0..MAX_PER_REQUEST + 2 {
            assert!(waiting.add(&n.to_string()));
        }
        assert!(!waiting.add("0"), "already waiting");
        let first = waiting.take();
        assert_eq!(first.len(), MAX_PER_REQUEST);
        assert_eq!(first[0], "0");
        assert!(!waiting.add("0"), "already asked");
        assert_eq!(waiting.take(), ["64", "65"]);
        assert!(waiting.take().is_empty());

        waiting.forget(&["0".to_string()]);
        assert!(waiting.add("0"), "a later list may ask again");
        assert!(!waiting.add("1"));
    }
}
