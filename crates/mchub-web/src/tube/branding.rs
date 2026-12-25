//! Community titles and thumbnails the server was still looking up when it sent a list.
//!
//! The list is drawn at once with the original titles. The cards marked `branding_pending` then
//! ask together, in one request, and change in place when the answer arrives. The videos beside the
//! player are asked for even where no card shows them, because autoplay picks from them and must
//! not open one whose community title the viewer filters.

use super::queue::TubeQueueItem;
use super::state::TubeUiContext;
use crate::api::{api_get, encode_uri_component};
use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{TubeBranding, TubeBrandingResponse, TubeVideoSummary};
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

    /// Adds every one of `videos` the server was still looking up. False when there was nothing new.
    pub fn add_pending(&mut self, videos: &[TubeVideoSummary]) -> bool {
        let pending = videos.iter().filter(|v| v.branding_pending);
        pending.filter(|v| self.add(&v.video_id)).count() > 0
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

/// What has arrived so far, and what still has to be asked for.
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
}

impl Default for LateBranding {
    fn default() -> Self {
        Self::new()
    }
}

impl TubeUiContext {
    /// Asks for what the server was still looking up when it sent `videos`.
    pub fn ask_branding(&self, videos: &[TubeVideoSummary]) {
        let late = &self.branding;
        let new = late
            .waiting
            .try_update_value(|waiting| waiting.add_pending(videos));
        if new == Some(true) && late.timer.with_value(Option::is_none) {
            self.send_branding_soon();
        }
    }

    fn send_branding_soon(self) {
        let timer = Timeout::new(ASK_AFTER_MS, move || self.send_branding());
        self.branding.timer.set_value(Some(timer));
    }

    fn send_branding(self) {
        let late = self.branding;
        let ids = late.waiting.try_update_value(Waiting::take);
        let Some(ids) = ids.filter(|ids| !ids.is_empty()) else {
            let _ = late.timer.try_set_value(None);
            return;
        };
        self.send_branding_soon();
        spawn_local(async move {
            let path = format!(
                "/api/hub/tube/branding?ids={}",
                encode_uri_component(&ids.join(","))
            );
            // Without an answer everything keeps its original title.
            let found = api_get::<TubeBrandingResponse>(&path).await;
            self.take_branding(&ids, found.map(|f| f.items).unwrap_or_default());
        });
    }

    /// Hands the answer for `asked` to the cards, the queue and what autoplay picks from.
    fn take_branding(&self, asked: &[String], found: Vec<TubeBranding>) {
        let late = &self.branding;
        let _ = late
            .waiting
            .try_update_value(|waiting| waiting.forget(asked));
        let _ = self.watch.try_maybe_update(|watch| {
            let related = watch.as_mut().map(|w| &mut w.related);
            (related.is_some_and(|r| brand_pending(r, asked, &found)), ())
        });
        if found.is_empty() {
            return;
        }
        let _ = self.queue.try_maybe_update(|q| (q.rebrand(&found), ()));
        let found = found.into_iter().map(|b| (b.video_id.clone(), b));
        let _ = late.known.try_update(|known| known.extend(found));
    }

    /// What has arrived for `video` since the server sent it (tracked).
    pub fn late_branding(&self, video: &TubeVideoSummary) -> Option<TubeBranding> {
        let known = self.branding.known;
        let pending = video.branding_pending;
        pending.then(|| known.with(|k| k.get(&video.video_id).cloned()))?
    }

    /// `video` as a queue entry, with the title and picture its card shows.
    pub fn queue_item(&self, video: &TubeVideoSummary) -> TubeQueueItem {
        untrack(|| {
            let mut video = video.clone();
            if let Some(late) = self.late_branding(&video) {
                put_on(&mut video, &late);
            }
            TubeQueueItem {
                title: self.display_title(&video),
                thumbnail_url: self.display_thumb(&video),
                ..TubeQueueItem::from(&video)
            }
        })
    }
}

/// Gives `video` its community title and thumbnail.
pub fn put_on(video: &mut TubeVideoSummary, late: &TubeBranding) {
    video.dearrow_title.clone_from(&late.title);
    video.dearrow_thumbnail_url.clone_from(&late.thumbnail_url);
}

/// Enters the answer for `asked` into a list, without the videos whose community title the viewer
/// filters. True if `videos` changed.
fn brand_pending(
    videos: &mut Vec<TubeVideoSummary>,
    asked: &[String],
    found: &[TubeBranding],
) -> bool {
    let mut changed = false;
    videos.retain_mut(|video| {
        if !video.branding_pending || !asked.contains(&video.video_id) {
            return true;
        }
        changed = true;
        video.branding_pending = false;
        let late = found.iter().find(|b| b.video_id == video.video_id);
        if let Some(late) = late {
            put_on(video, late);
        }
        !late.is_some_and(|late| late.filtered)
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tube::state::provide_tube_context;
    use mchub_models::TubeWatchResponse;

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

    fn pending(id: &str) -> TubeVideoSummary {
        TubeVideoSummary {
            video_id: id.into(),
            title: format!("Original {id}"),
            thumbnail_url: format!("/{id}.jpg"),
            branding_pending: true,
            ..TubeVideoSummary::default()
        }
    }

    #[test]
    fn only_what_is_still_looked_up_is_asked_for() {
        let mut waiting = Waiting::default();
        let mut list = vec![pending("a"), pending("b"), pending("c")];
        list[1].branding_pending = false;
        assert!(waiting.add_pending(&list));
        assert_eq!(waiting.take(), ["a", "c"]);
        assert!(!waiting.add_pending(&list), "under way");
        assert!(waiting.take().is_empty());
    }

    fn community(id: &str, filtered: bool) -> TubeBranding {
        TubeBranding {
            video_id: id.into(),
            title: Some(format!("Community {id}")),
            thumbnail_url: Some(format!("/{id}-community.jpg")),
            filtered,
        }
    }

    fn with_tube(test: impl FnOnce(TubeUiContext)) {
        let owner = Owner::new();
        owner.with(|| {
            let tube = provide_tube_context();
            tube.prefs.update(|e| {
                e.prefs.autoplay = true;
                e.prefs.dearrow.titles = true;
                e.prefs.dearrow.thumbnails = true;
            });
            test(tube);
        });
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn autoplay_goes_by_titles_that_came_after_the_page() {
        with_tube(|tube| {
            tube.watch.set(Some(TubeWatchResponse {
                related: vec![pending("a"), pending("b"), pending("c")],
                up_next_id: Some("a".into()),
                ..TubeWatchResponse::default()
            }));
            let next = || tube.next_up().unwrap().0;
            assert_eq!(next().video_id, "a");

            // The viewer filters what the community calls the first one.
            tube.take_branding(
                &ids(&["a", "b"]),
                vec![community("a", true), community("b", false)],
            );
            assert_eq!(next().video_id, "b");
            assert_eq!(next().title, "Community b");
            assert_eq!(next().thumbnail_url, "/b-community.jpg");
            let still_pending = tube.watch.with_untracked(|w| {
                let related = &w.as_ref().unwrap().related;
                related
                    .iter()
                    .map(|v| v.branding_pending)
                    .collect::<Vec<_>>()
            });
            assert_eq!(still_pending, [false, true], "only what was asked for");

            // No answer: the original stays, and is not asked for over and over.
            tube.take_branding(&ids(&["c"]), Vec::new());
            tube.watch.with_untracked(|w| {
                let last = &w.as_ref().unwrap().related[1];
                assert!(!last.branding_pending && last.dearrow_title.is_none());
            });
        });
    }

    #[test]
    fn the_queue_shows_what_the_card_shows() {
        with_tube(|tube| {
            let (early, late) = (pending("early"), pending("late"));
            let item = tube.queue_item(&early);
            assert_eq!(item.title, "Original early");
            tube.queue.update(|q| {
                q.enqueue(item);
            });
            let found = vec![community("early", false), community("late", false)];
            tube.take_branding(&ids(&["early", "late"]), found);
            let queued = tube.queue.with_untracked(|q| q.items()[0].clone());
            assert_eq!(queued.title, "Community early");
            assert_eq!(queued.thumbnail_url, "/early-community.jpg");
            assert_eq!(tube.queue_item(&late).title, "Community late");

            tube.prefs.update(|e| e.prefs.dearrow.titles = false);
            assert_eq!(tube.queue_item(&late).title, "Original late");
        });
    }
}
