//! Getting the next video ready before it is chosen.
//!
//! Pointing at a card for a moment, pressing it, or tabbing to it is a good sign that it will
//! be opened. The server is told then, so the answer is ready when the click comes. Never on
//! metered or slow connections, and never the same video twice in a row.

use crate::tube::routing::{parse_tube_view, TubeView};

/// Resting on a card this long counts as interest; crossing it does not.
const HOVER_MS: u32 = 120;
/// A finger that starts scrolling is recognised within this time.
const TOUCH_MS: u32 = 40;
/// The server keeps what it prepared for longer than this.
const REPEAT_MS: f64 = 4.0 * 60_000.0;
/// Below the server's own limit per person.
const PER_MINUTE: usize = 15;

/// What the browser says about the connection (empty where it says nothing).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LinkHints {
    pub save_data: bool,
    pub effective_type: String,
}

impl LinkHints {
    pub fn allows_prefetch(&self) -> bool {
        !self.save_data && !matches!(self.effective_type.as_str(), "slow-2g" | "2g" | "3g")
    }
}

/// Limits how often the server is asked.
#[derive(Clone, Debug, Default)]
pub struct PrefetchGate {
    asked: Vec<(String, f64)>,
}

impl PrefetchGate {
    /// Whether to ask for `video_id` now. A yes is remembered.
    pub fn admit(&mut self, video_id: &str, now_ms: f64) -> bool {
        self.asked.retain(|(_, at)| now_ms - at < REPEAT_MS);
        let recent = self
            .asked
            .iter()
            .filter(|(_, at)| now_ms - at < 60_000.0)
            .count();
        if recent >= PER_MINUTE || self.asked.iter().any(|(id, _)| id == video_id) {
            return false;
        }
        self.asked.push((video_id.to_string(), now_ms));
        true
    }
}

/// The video a link opens.
pub fn video_of_href(href: &str) -> Option<String> {
    match parse_tube_view(href) {
        TubeView::Watch { video_id, .. } if href.starts_with('/') => Some(video_id),
        _ => None,
    }
}

pub(crate) use watching::listen;

mod watching {
    use super::{video_of_href, HOVER_MS, TOUCH_MS};
    use crate::tube::state::TubeUiContext;
    use gloo_events::EventListener;
    use gloo_timers::callback::Timeout;
    use std::cell::RefCell;
    use std::rc::Rc;
    use wasm_bindgen::JsCast;
    use web_sys::{Element, Event, PointerEvent};

    /// The video waiting for its moment to pass.
    type Pending = Rc<RefCell<Option<(String, Timeout)>>>;
    type Handler = Box<dyn Fn(&Event, &Pending)>;

    fn video_under(event: &Event) -> Option<String> {
        let element: Element = event.target()?.dyn_into().ok()?;
        let link = element
            .closest("[data-tube-prefetch], a[href*='/watch?v='], a[href*='/shorts/']")
            .ok()??;
        link.get_attribute("data-tube-prefetch")
            .filter(|id| !id.is_empty())
            .or_else(|| video_of_href(&link.get_attribute("href")?))
    }

    fn after(pending: &Pending, id: String, delay_ms: u32, tube: TubeUiContext) {
        if pending
            .borrow()
            .as_ref()
            .is_some_and(|(waiting, _)| *waiting == id)
        {
            return;
        }
        let video_id = id.clone();
        let timer = Timeout::new(delay_ms, move || tube.prefetch(&video_id));
        *pending.borrow_mut() = Some((id, timer));
    }

    /// Watches every card and queue row of the page through a few listeners on the document.
    pub(crate) fn listen(tube: TubeUiContext) -> Vec<EventListener> {
        let Some(document) = web_sys::window().and_then(|w| w.document()) else {
            return Vec::new();
        };
        let pending = Pending::default();
        let on = |name: &'static str, f: Handler| {
            let pending = Rc::clone(&pending);
            EventListener::new(&document, name, move |event| f(event, &pending))
        };
        vec![
            on(
                "pointerover",
                Box::new(move |event, pending| {
                    let touch = event
                        .dyn_ref::<PointerEvent>()
                        .is_none_or(|e| e.pointer_type() == "touch");
                    if touch {
                        return;
                    }
                    match video_under(event) {
                        Some(id) => after(pending, id, HOVER_MS, tube),
                        None => *pending.borrow_mut() = None,
                    }
                }),
            ),
            on(
                "pointerdown",
                Box::new(move |event, pending| {
                    let Some(pointer) = event.dyn_ref::<PointerEvent>() else {
                        return;
                    };
                    let Some(id) = video_under(event).filter(|_| pointer.button() == 0) else {
                        return;
                    };
                    if pointer.pointer_type() == "touch" {
                        after(pending, id, TOUCH_MS, tube);
                    } else if !(pointer.ctrl_key() || pointer.meta_key() || pointer.shift_key()) {
                        *pending.borrow_mut() = None;
                        tube.prime_click(&id);
                    }
                }),
            ),
            // The browser took the finger over for scrolling.
            on(
                "pointercancel",
                Box::new(|_, pending| *pending.borrow_mut() = None),
            ),
            on(
                "focusin",
                Box::new(move |event, pending| {
                    let keyboard = event
                        .target()
                        .and_then(|t| t.dyn_into::<Element>().ok())
                        .is_some_and(|el| el.matches(":focus-visible").unwrap_or(false));
                    if !keyboard {
                        return;
                    }
                    match video_under(event) {
                        Some(id) => after(pending, id, HOVER_MS, tube),
                        None => *pending.borrow_mut() = None,
                    }
                }),
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metered_and_slow_connections_are_left_alone() {
        let link = |save_data, kind: &str| LinkHints {
            save_data,
            effective_type: kind.into(),
        };
        assert!(link(false, "4g").allows_prefetch());
        assert!(
            link(false, "").allows_prefetch(),
            "Safari and Firefox say nothing"
        );
        assert!(!link(true, "4g").allows_prefetch());
        for slow in ["slow-2g", "2g", "3g"] {
            assert!(!link(false, slow).allows_prefetch());
        }
        let parsed: LinkHints =
            serde_json::from_str(r#"{"saveData":true,"effectiveType":"4g","downlink":10}"#)
                .unwrap();
        assert!(parsed.save_data);
    }

    #[test]
    fn a_video_is_asked_for_once() {
        let mut gate = PrefetchGate::default();
        assert!(gate.admit("aaaaaaaaaaa", 0.0));
        assert!(!gate.admit("aaaaaaaaaaa", 1_000.0));
        assert!(gate.admit("bbbbbbbbbbb", 1_000.0));
        assert!(gate.admit("aaaaaaaaaaa", REPEAT_MS));
    }

    #[test]
    fn sweeping_over_a_wall_of_cards_is_bounded() {
        let mut gate = PrefetchGate::default();
        let asked = (0..200)
            .filter(|n| gate.admit(&format!("video{n:06}"), f64::from(*n) * 100.0))
            .count();
        assert_eq!(asked, PER_MINUTE);
        assert!(gate.admit("later_video", 61_000.0));
        assert!(gate.asked.len() <= PER_MINUTE * 5);
    }

    #[test]
    fn only_links_to_videos_count() {
        assert_eq!(
            video_of_href("/youtube/watch?v=dQw4w9WgXcQ&list=PL1").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(video_of_href("/youtube/channel/UC123"), None);
        assert_eq!(video_of_href("/youtube"), None);
        assert_eq!(
            video_of_href("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            None,
            "leaves McHub"
        );
    }
}
