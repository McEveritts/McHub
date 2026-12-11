//! Local reactive UI state, OSD auto-hide scheduling, focus trapping, and DOM focus helpers.

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, KeyboardEvent};

use crate::player::{PlayerController, PlayerStatus};

pub const OSD_HIDE_DELAY_MS: u32 = 3_000;
const FEEDBACK_CLEAR_DELAY_MS: u32 = 680;
const FOCUSABLE_SELECTOR: &str = "button:not([disabled]):not([tabindex='-1']), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])";
const MENU_ITEM_SELECTOR: &str = "[role='menuitem']:not([disabled]), [role='menuitemradio']:not([disabled]), [role='menuitemcheckbox']:not([disabled])";

/// Active submenu inside the Settings popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsView {
    #[default]
    Root,
    Quality,
    Speed,
    Aspect,
    SubtitleStyle,
    SubtitleOffset,
    SecondarySubtitle,
    Version,
    Segments,
}

/// Anchored popover menu above the bottom control bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerMenu {
    Subtitles,
    Audio,
    Settings(SettingsView),
}

/// Side sheet on desktop, bottom sheet on mobile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerPanel {
    Episodes,
    Chapters,
    Channels,
    Chat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedbackSide {
    Left,
    Center,
    Right,
}

/// Ephemeral visual feedback shown over the stage for keyboard actions and double-tap seeks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeekFeedback {
    pub id: u64,
    pub side: FeedbackSide,
    pub label: String,
    pub ripple: bool,
    pub delta_secs: i64,
}

/// Ephemeral, UI-only state shared across the native player sub-components.
#[derive(Clone, Copy)]
pub struct UiState {
    pub osd_visible: RwSignal<bool>,
    pub focus_in_osd: RwSignal<bool>,
    pub pointer_in_chrome: RwSignal<bool>,
    pub active_menu: RwSignal<Option<PlayerMenu>>,
    pub active_panel: RwSignal<Option<PlayerPanel>>,
    pub stats_open: RwSignal<bool>,
    pub shortcuts_open: RwSignal<bool>,
    pub show_remaining: RwSignal<bool>,
    pub scrubbing: RwSignal<bool>,
    pub scrub_secs: RwSignal<Option<f64>>,
    pub seek_feedback: RwSignal<Option<SeekFeedback>>,
    pub announce_a: RwSignal<String>,
    pub announce_b: RwSignal<String>,
    announce_slot: RwSignal<bool>,
    osd_seq: RwSignal<u64>,
    feedback_seq: RwSignal<u64>,
    last_trigger_id: StoredValue<Option<String>>,
    pub root_ref: NodeRef<leptos::html::Div>,
}

impl UiState {
    pub fn new(root_ref: NodeRef<leptos::html::Div>) -> Self {
        Self {
            osd_visible: RwSignal::new(true),
            focus_in_osd: RwSignal::new(false),
            pointer_in_chrome: RwSignal::new(false),
            active_menu: RwSignal::new(None),
            active_panel: RwSignal::new(None),
            stats_open: RwSignal::new(false),
            shortcuts_open: RwSignal::new(false),
            show_remaining: RwSignal::new(false),
            scrubbing: RwSignal::new(false),
            scrub_secs: RwSignal::new(None),
            seek_feedback: RwSignal::new(None),
            announce_a: RwSignal::new(String::new()),
            announce_b: RwSignal::new(String::new()),
            announce_slot: RwSignal::new(false),
            osd_seq: RwSignal::new(0),
            feedback_seq: RwSignal::new(0),
            last_trigger_id: StoredValue::new(None),
            root_ref,
        }
    }

    /// True while the player's chrome bars should stay visible during active media playback.
    pub fn chrome_visible(&self, controller: PlayerController) -> bool {
        let status = controller.status.get();
        if status != PlayerStatus::Playing {
            return true;
        }
        self.osd_visible.get()
            || self.active_menu.get().is_some()
            || self.active_panel.get().is_some()
            || self.shortcuts_open.get()
            || self.scrubbing.get()
            || controller.seeking.get()
            || self.focus_in_osd.get()
            || self.pointer_in_chrome.get()
    }

    /// Reveal the OSD and restart the 3-second auto-hide timer.
    pub fn bump_osd(&self, controller: PlayerController) {
        let _ = self.osd_visible.try_set(true);
        let next_seq = self
            .osd_seq
            .try_get_untracked()
            .unwrap_or(0)
            .wrapping_add(1);
        let _ = self.osd_seq.try_set(next_seq);
        let ui = *self;
        Timeout::new(OSD_HIDE_DELAY_MS, move || {
            if ui.osd_seq.try_get_untracked() != Some(next_seq) {
                return;
            }
            let pinned = controller.status.try_get_untracked() != Some(PlayerStatus::Playing)
                || ui.active_menu.try_get_untracked().flatten().is_some()
                || ui.active_panel.try_get_untracked().flatten().is_some()
                || ui.shortcuts_open.try_get_untracked().unwrap_or(false)
                || ui.scrubbing.try_get_untracked().unwrap_or(false)
                || controller.seeking.try_get_untracked().unwrap_or(false)
                || ui.focus_in_osd.try_get_untracked().unwrap_or(false)
                || ui.pointer_in_chrome.try_get_untracked().unwrap_or(false);
            if !pinned {
                let _ = ui.osd_visible.try_set(false);
            }
        })
        .forget();
    }

    /// Toggle the OSD immediately (used for single taps on touch screens).
    pub fn toggle_osd(&self, controller: PlayerController) {
        if self.osd_visible.get_untracked()
            && controller.status.get_untracked() == PlayerStatus::Playing
        {
            self.osd_seq.update(|s| *s = s.wrapping_add(1));
            self.focus_in_osd.set(false);
            self.pointer_in_chrome.set(false);
            self.osd_visible.set(false);
        } else {
            self.bump_osd(controller);
        }
    }

    /// Toggle an anchored menu popover, preserving the invoking trigger id for focus return.
    pub fn toggle_menu(&self, menu: PlayerMenu, trigger_id: &str, controller: PlayerController) {
        let same = matches!(
            (self.active_menu.get_untracked(), menu),
            (Some(PlayerMenu::Subtitles), PlayerMenu::Subtitles)
                | (Some(PlayerMenu::Audio), PlayerMenu::Audio)
                | (Some(PlayerMenu::Settings(_)), PlayerMenu::Settings(_))
        );
        if same {
            self.close_overlays();
        } else {
            self.last_trigger_id.set_value(Some(trigger_id.to_string()));
            self.active_panel.set(None);
            self.shortcuts_open.set(false);
            self.active_menu.set(Some(menu));
            self.bump_osd(controller);
        }
    }

    /// Toggle a side/bottom panel sheet, preserving the invoking trigger id for focus return.
    pub fn toggle_panel(&self, panel: PlayerPanel, trigger_id: &str, controller: PlayerController) {
        if self.active_panel.get_untracked() == Some(panel) {
            self.close_overlays();
        } else {
            self.last_trigger_id.set_value(Some(trigger_id.to_string()));
            self.active_menu.set(None);
            self.shortcuts_open.set(false);
            self.active_panel.set(Some(panel));
            self.bump_osd(controller);
        }
    }

    /// Open the keyboard shortcuts dialog (saving trigger focus if not already captured).
    pub fn open_shortcuts(&self, trigger_id: Option<&str>, controller: PlayerController) {
        if let Some(id) = trigger_id {
            self.last_trigger_id.set_value(Some(id.to_string()));
        }
        self.active_menu.set(None);
        self.active_panel.set(None);
        self.shortcuts_open.set(true);
        self.bump_osd(controller);
    }

    /// Close the active menu, panel, or shortcuts modal and return focus to its trigger button.
    pub fn close_overlays(&self) {
        let had_overlay = self.active_menu.get_untracked().is_some()
            || self.active_panel.get_untracked().is_some()
            || self.shortcuts_open.get_untracked();
        self.active_menu.set(None);
        self.active_panel.set(None);
        self.shortcuts_open.set(false);
        if had_overlay {
            let trigger = self
                .last_trigger_id
                .try_update_value(|slot| slot.take())
                .flatten();
            if let Some(id) = trigger {
                Timeout::new(0, move || crate::api::focus_by_id(&id)).forget();
            }
        }
    }

    /// Dismiss open overlays without pulling focus back onto a control bar button (used on bare stage taps).
    pub fn dismiss_overlays_quietly(&self) {
        self.active_menu.set(None);
        self.active_panel.set(None);
        self.shortcuts_open.set(false);
        self.last_trigger_id.set_value(None);
    }

    /// Show a brief status chip (or touch ripple zone) that fades after a short timeout.
    pub fn show_feedback(&self, side: FeedbackSide, label: impl Into<String>, ripple: bool) {
        self.set_feedback_inner(side, label.into(), ripple, 0);
    }

    /// Show cumulative seek feedback so rapid taps/key presses read e.g. `+30 s`, `+60 s`.
    pub fn show_seek_delta(&self, delta_secs: i64, ripple: bool) {
        let side = if delta_secs < 0 {
            FeedbackSide::Left
        } else {
            FeedbackSide::Right
        };
        let total = self
            .seek_feedback
            .try_get_untracked()
            .flatten()
            .filter(|prev| prev.side == side && prev.delta_secs != 0 && prev.ripple == ripple)
            .map_or(delta_secs, |prev| prev.delta_secs + delta_secs);
        let label = if total < 0 {
            format!("{}{} s", super::format::MINUS, total.unsigned_abs())
        } else {
            format!("+{total} s")
        };
        self.set_feedback_inner(side, label, ripple, total);
    }

    fn set_feedback_inner(&self, side: FeedbackSide, label: String, ripple: bool, delta_secs: i64) {
        let seq = self
            .feedback_seq
            .try_get_untracked()
            .unwrap_or(0)
            .wrapping_add(1);
        let _ = self.feedback_seq.try_set(seq);
        let _ = self.seek_feedback.try_set(Some(SeekFeedback {
            id: seq,
            side,
            label,
            ripple,
            delta_secs,
        }));
        let ui = *self;
        Timeout::new(FEEDBACK_CLEAR_DELAY_MS, move || {
            if ui.feedback_seq.try_get_untracked() == Some(seq) {
                let _ = ui.seek_feedback.try_set(None);
            }
        })
        .forget();
    }

    /// Push a polite screen-reader announcement, alternating nodes so repeated strings re-announce.
    pub fn announce(&self, message: impl Into<String>) {
        let msg = message.into();
        let use_b = self.announce_slot.try_get_untracked().unwrap_or(false);
        let _ = self.announce_slot.try_set(!use_b);
        if use_b {
            let _ = self.announce_a.try_set(String::new());
            let _ = self.announce_b.try_set(msg);
        } else {
            let _ = self.announce_b.try_set(String::new());
            let _ = self.announce_a.try_set(msg);
        }
    }

    pub fn focus_stage(&self) {
        if let Some(root) = self.root_ref.get_untracked() {
            let _ = root.focus();
        }
    }
}

/// Exit `/watch`, leaving fullscreen via the controller first when active.
pub fn exit_watch(controller: PlayerController) {
    if controller.fullscreen.get_untracked() {
        controller.toggle_fullscreen();
    }
    crate::shell::navigate_back_from_watch(crate::app());
}

/// Whether the current viewport uses the compact bottom-sheet mobile breakpoint.
pub fn is_compact_viewport() -> bool {
    web_sys::window()
        .and_then(|w| w.inner_width().ok())
        .and_then(|v| v.as_f64())
        .is_some_and(|w| w < 768.0)
}

/// True when focus or the event target resides inside an editable text field.
pub fn is_editable_target(ev: &KeyboardEvent) -> bool {
    let check_el = |el: Element| {
        let tag = el.tag_name().to_ascii_uppercase();
        if matches!(tag.as_str(), "INPUT" | "TEXTAREA" | "SELECT") {
            let input_type = el
                .get_attribute("type")
                .unwrap_or_default()
                .to_ascii_lowercase();
            // Range sliders handle arrows natively but still count as non-text for hotkeys below.
            return tag != "INPUT" || input_type != "range";
        }
        el.get_attribute("contenteditable")
            .is_some_and(|v| v != "false")
    };
    if let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) {
        if check_el(target) {
            return true;
        }
    }
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .is_some_and(check_el)
}

fn collect_visible(container: &Element, selector: &str) -> Vec<HtmlElement> {
    let Ok(list) = container.query_selector_all(selector) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for idx in 0..list.length() {
        let Some(node) = list.item(idx) else {
            continue;
        };
        let Ok(html) = node.dyn_into::<HtmlElement>() else {
            continue;
        };
        let rect = html.get_bounding_client_rect();
        if rect.width() > 0.0 || rect.height() > 0.0 {
            out.push(html);
        }
    }
    out
}

/// Keep `Tab` / `Shift+Tab` cycling strictly inside `container`.
pub fn trap_tab_focus(container: &Element, ev: &KeyboardEvent) {
    if ev.key() != "Tab" {
        return;
    }
    let items = collect_visible(container, FOCUSABLE_SELECTOR);
    if items.is_empty() {
        ev.prevent_default();
        return;
    }
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let current_idx = active
        .as_ref()
        .and_then(|act| items.iter().position(|el| el.as_ref() as &Element == act));
    let next_idx = if ev.shift_key() {
        match current_idx {
            Some(0) | None => items.len() - 1,
            Some(i) => i - 1,
        }
    } else {
        match current_idx {
            Some(i) if i + 1 < items.len() => i + 1,
            _ => 0,
        }
    };
    ev.prevent_default();
    let _ = items[next_idx].focus();
}

/// Support WAI-ARIA vertical arrow / Home / End focus movement inside a `role="menu"` popover.
pub fn handle_menu_arrow_keys(container: &Element, ev: &KeyboardEvent) {
    let key = ev.key();
    if !matches!(key.as_str(), "ArrowDown" | "ArrowUp" | "Home" | "End") {
        return;
    }
    let items = collect_visible(container, MENU_ITEM_SELECTOR);
    if items.is_empty() {
        return;
    }
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let current_idx = active
        .as_ref()
        .and_then(|act| items.iter().position(|el| el.as_ref() as &Element == act));
    let target = match key.as_str() {
        "ArrowDown" => current_idx.map_or(0, |i| (i + 1) % items.len()),
        "ArrowUp" => current_idx.map_or(items.len() - 1, |i| {
            if i == 0 {
                items.len() - 1
            } else {
                i - 1
            }
        }),
        "Home" => 0,
        _ => items.len() - 1,
    };
    ev.prevent_default();
    let _ = items[target].focus();
}

/// Move focus to the preferred element inside a freshly mounted menu or dialog container.
pub fn focus_initial_in(container: &Element, prefer_selector: Option<&str>) {
    if let Some(sel) = prefer_selector {
        let preferred = collect_visible(container, sel);
        if let Some(first) = preferred.first() {
            let _ = first.focus();
            return;
        }
    }
    let items = collect_visible(container, FOCUSABLE_SELECTOR);
    if let Some(first) = items.first() {
        let _ = first.focus();
    }
}
