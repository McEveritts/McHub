//! Shared accessible dialog focus-trapping helpers and debounced window resize listener.

use std::panic::AssertUnwindSafe;
use std::rc::Rc;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use wasm_bindgen::JsCast;

fn is_subtree_hidden(el: &web_sys::Element) -> bool {
    el.has_attribute("hidden")
        || el.has_attribute("inert")
        || el.get_attribute("aria-hidden").as_deref() == Some("true")
}

fn is_disabled(el: &web_sys::Element) -> bool {
    el.has_attribute("disabled") || el.get_attribute("aria-disabled").as_deref() == Some("true")
}

fn is_focusable(el: &web_sys::Element) -> bool {
    if is_disabled(el) {
        return false;
    }
    let tag = el.tag_name();
    if tag.eq_ignore_ascii_case("input")
        && el
            .get_attribute("type")
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("hidden"))
    {
        return false;
    }
    let parsed_tabindex = el
        .get_attribute("tabindex")
        .and_then(|v| v.trim().parse::<i32>().ok());
    if let Some(tabindex) = parsed_tabindex {
        return tabindex >= 0;
    }
    tag.eq_ignore_ascii_case("button")
        || tag.eq_ignore_ascii_case("input")
        || tag.eq_ignore_ascii_case("select")
        || tag.eq_ignore_ascii_case("textarea")
        || tag.eq_ignore_ascii_case("summary")
        || (tag.eq_ignore_ascii_case("a") && el.has_attribute("href"))
}

fn push_if_focusable(el: &web_sys::Element, out: &mut Vec<web_sys::HtmlElement>) {
    if !is_focusable(el) {
        return;
    }
    // Rely on rendered box dimensions rather than `offset_parent()` alone so
    // `position: fixed` controls (such as pinned close buttons) stay focusable.
    let rect = el.get_bounding_client_rect();
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    if let Ok(html_el) = el.clone().dyn_into::<web_sys::HtmlElement>() {
        out.push(html_el);
    }
}

fn collect_closed_details_summary(details: &web_sys::Element, out: &mut Vec<web_sys::HtmlElement>) {
    let mut inner = details.first_element_child();
    while let Some(sub) = inner {
        if sub.tag_name().eq_ignore_ascii_case("summary") {
            if !is_subtree_hidden(&sub) {
                push_if_focusable(&sub, out);
                collect_focusables(&sub, out);
            }
            return;
        }
        inner = sub.next_element_sibling();
    }
}

/// Collect visible, keyboard-focusable descendant elements inside `root` in DOM order.
pub fn collect_focusables(root: &web_sys::Element, out: &mut Vec<web_sys::HtmlElement>) {
    let mut child = root.first_element_child();
    while let Some(el) = child {
        if !is_subtree_hidden(&el) {
            push_if_focusable(&el, out);
            let tag = el.tag_name();
            if tag.eq_ignore_ascii_case("details") && !el.has_attribute("open") {
                collect_closed_details_summary(&el, out);
            } else if !(is_disabled(&el) && tag.eq_ignore_ascii_case("fieldset")) {
                collect_focusables(&el, out);
            }
        }
        child = el.next_element_sibling();
    }
}

/// Trap `Tab` and `Shift+Tab` keyboard navigation within `container`.
pub fn trap_tab_in_element(ev: &web_sys::KeyboardEvent, container: &web_sys::Element) {
    if ev.key() != "Tab" {
        return;
    }
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let mut focusables = Vec::new();
    collect_focusables(container, &mut focusables);
    let (Some(first), Some(last)) = (focusables.first(), focusables.last()) else {
        ev.prevent_default();
        if let Some(html) = container.dyn_ref::<web_sys::HtmlElement>() {
            let _ = html.focus();
        }
        return;
    };
    let active = doc.active_element();
    let active_idx = active.as_ref().and_then(|act| {
        let act_node: &web_sys::Node = act.as_ref();
        focusables.iter().position(|el| {
            let el_node: &web_sys::Node = el.as_ref();
            el_node == act_node
        })
    });
    let last_idx = focusables.len().saturating_sub(1);
    if ev.shift_key() {
        if active_idx.is_none_or(|idx| idx == 0) {
            ev.prevent_default();
            let _ = last.focus();
        }
    } else if active_idx.is_none_or(|idx| idx == last_idx) {
        ev.prevent_default();
        let _ = first.focus();
    }
}

/// Look up `container_id` in the active document and trap `Tab` navigation within it.
pub fn trap_tab_in_id(ev: &web_sys::KeyboardEvent, container_id: &str) {
    if ev.key() != "Tab" {
        return;
    }
    let Some(container) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(container_id))
    else {
        return;
    };
    trap_tab_in_element(ev, &container);
}

/// Register a debounced `window` `resize` listener that cancels pending timers and
/// removes the listener when the current reactive owner is cleaned up.
pub fn use_debounced_resize(delay_ms: u32, callback: impl Fn() + 'static) {
    let timer = StoredValue::new_local(None::<Timeout>);
    let callback: Rc<dyn Fn()> = Rc::new(callback);
    let handle = window_event_listener(leptos::ev::resize, move |_| {
        // Force Rust 2021 to capture the entire `AssertUnwindSafe` wrapper rather than its
        // inner `Rc` field so `gloo-timers` 0.4's unwind-safety bound holds under unwind builds.
        let cb = AssertUnwindSafe(Rc::clone(&callback));
        let next = Timeout::new(delay_ms, move || {
            let _ = &cb;
            (cb.0)();
        });
        let _ = timer.try_set_value(Some(next));
    });
    on_cleanup(move || {
        handle.remove();
        let _ = timer.try_set_value(None);
    });
}
