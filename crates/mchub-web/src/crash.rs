//! The page shown after the app itself crashes.
//!
//! WASM builds abort on a panic, so afterwards nothing in Rust can be relied on, Leptos
//! included. The page is built with plain DOM calls, and its Reload control is a link that the
//! browser handles without any of our code.

use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicBool, Ordering};

use wasm_bindgen::JsValue;
use web_sys::{Document, Element};

static SHOWN: AtomicBool = AtomicBool::new(false);

/// Install before mounting the app, so a crash during start-up is covered too.
pub fn install_hook() {
    std::panic::set_hook(Box::new(on_panic));
}

/// Must never panic itself: a step that fails is skipped, not unwrapped.
fn on_panic(info: &PanicHookInfo<'_>) {
    web_sys::console::error_1(&JsValue::from_str(&format!(
        "McHub {} crashed: {info}",
        crate::WEB_BUILD_ID
    )));
    // Timers and listeners outlive the crash and may panic again on the broken state.
    if !SHOWN.swap(true, Ordering::Relaxed) {
        let _ = show_crash_page();
    }
}

fn show_crash_page() -> Option<()> {
    let document = web_sys::window()?.document()?;
    let body = document.body()?;

    let page = element(&document, "div", "af-login-page")?;
    page.set_attribute("role", "alert").ok()?;
    let content = element(&document, "div", "af-v2-empty")?;
    page.append_child(&content).ok()?;
    for (tag, class, text) in [
        ("h1", "af-v2-empty-title", "Something went wrong"),
        (
            "p",
            "af-v2-empty-hint",
            "McHub stopped working on this page. Reload to continue.",
        ),
        ("a", "af-v2-btn-primary", "Reload"),
    ] {
        let node = element(&document, tag, class)?;
        node.set_text_content(Some(text));
        if tag == "a" {
            // An empty address is the current page.
            node.set_attribute("href", "").ok()?;
        }
        content.append_child(&node).ok()?;
    }

    body.set_text_content(None);
    body.append_child(&page).ok()?;
    Some(())
}

fn element(document: &Document, tag: &str, class: &str) -> Option<Element> {
    let element = document.create_element(tag).ok()?;
    element.set_class_name(class);
    Some(element)
}
