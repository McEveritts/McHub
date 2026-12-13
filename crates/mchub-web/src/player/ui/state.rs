//! Local reactive UI state, OSD auto-hide scheduling, focus trapping, and DOM focus helpers.

use std::cell::Cell;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, KeyboardEvent};

use crate::player::{PlayerController, PlayerStatus};

/// Update a reactive signal only when `val` differs from the current untracked value.
pub(super) fn set_if_changed<T: PartialEq + Send + Sync + 'static>(sig: RwSignal<T>, val: T) {
    if sig.try_with_untracked(|cur| *cur != val) == Some(true) {
        let _ = sig.try_set(val);
    }
}

/// Zero-allocation static `"true"` / `"false"` for HTML `data-*` and `aria-*` attributes.
#[inline]
pub(super) fn bool_attr(v: bool) -> &'static str {
    if v {
        "true"
    } else {
        "false"
    }
}

pub const OSD_HIDE_DELAY_MS: u32 = 3_000;
const FEEDBACK_CLEAR_DELAY_MS: u32 = 680;
const KBD_PREVIEW_CLEAR_DELAY_MS: u32 = 1_200;
const FOCUSABLE_SELECTOR: &str = "button:not([disabled]):not([tabindex='-1']), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])";
const MENU_ITEM_SELECTOR: &str = "[role='menuitem']:not([disabled]), [role='menuitemradio']:not([disabled]), [role='menuitemcheckbox']:not([disabled])";

/// Active view inside the Subtitles (CC) popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubtitlesView {
    #[default]
    Root,
    Style,
    Offset,
    Secondary,
    Search,
}

/// Active submenu inside the Settings popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsView {
    #[default]
    Root,
    Quality,
    Speed,
    Aspect,
    Version,
    SkipLengths,
    Segments,
    SleepTimer,
}

/// Anchored popover menu above the bottom control bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerMenu {
    Subtitles(SubtitlesView),
    Audio,
    Settings(SettingsView),
}

/// Side sheet on desktop, docked or bottom sheet on compact viewports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerPanel {
    Episodes,
    Chapters,
    Channels,
    Chat,
}

impl PlayerPanel {
    pub fn attr(self) -> &'static str {
        match self {
            Self::Episodes => "episodes",
            Self::Chapters => "chapters",
            Self::Channels => "channels",
            Self::Chat => "chat",
        }
    }
}

/// Secondary time display mode cycled by clicking the time readout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimeDisplayMode {
    /// Elapsed / total duration (`12:14 / 42:30`).
    #[default]
    Total,
    /// Elapsed / time remaining (`12:14 / −30:16`).
    Remaining,
}

impl TimeDisplayMode {
    pub fn next(self) -> Self {
        match self {
            Self::Total => Self::Remaining,
            Self::Remaining => Self::Total,
        }
    }

    /// `data-mode` value on the time button, for layout rules.
    pub fn attr(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::Remaining => "remaining",
        }
    }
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
    pub pointer_down_in_chrome: RwSignal<bool>,
    /// True for a moment after a press on Skip or Up Next acted while the controls were hidden:
    /// the controls that appear, and the stage, ignore taps meanwhile (see `guard_taps_briefly`).
    pub tap_guard: RwSignal<bool>,
    pub active_menu: RwSignal<Option<PlayerMenu>>,
    pub active_panel: RwSignal<Option<PlayerPanel>>,
    pub stats_open: RwSignal<bool>,
    pub shortcuts_open: RwSignal<bool>,
    pub time_mode: RwSignal<TimeDisplayMode>,
    pub repeat_one: RwSignal<bool>,
    pub scrubbing: RwSignal<bool>,
    pub scrub_secs: RwSignal<Option<f64>>,
    pub kbd_seek_preview: RwSignal<Option<f64>>,
    pub seek_preview_active: RwSignal<bool>,
    pub seek_feedback: RwSignal<Option<SeekFeedback>>,
    pub compact_viewport: RwSignal<bool>,
    pub announce_a: RwSignal<String>,
    pub announce_b: RwSignal<String>,
    announce_slot: StoredValue<Cell<bool>, LocalStorage>,
    osd_seq: StoredValue<Cell<u64>, LocalStorage>,
    osd_deadline_ms: StoredValue<Cell<f64>, LocalStorage>,
    osd_timer_active: StoredValue<Cell<bool>, LocalStorage>,
    feedback_seq: StoredValue<Cell<u64>, LocalStorage>,
    kbd_preview_seq: StoredValue<Cell<u64>, LocalStorage>,
    osd_timer: StoredValue<Option<Timeout>, LocalStorage>,
    feedback_timer: StoredValue<Option<Timeout>, LocalStorage>,
    focus_timer: StoredValue<Option<Timeout>, LocalStorage>,
    /// Kept apart from `focus_timer` so a rescue never cancels a keyboard close's focus return.
    rescue_timer: StoredValue<Option<Timeout>, LocalStorage>,
    tap_guard_timer: StoredValue<Option<Timeout>, LocalStorage>,
    /// True from a keyboard close until focus lands on its trigger or falls back.
    focus_return_pending: StoredValue<bool>,
    kbd_preview_timer: StoredValue<Option<Timeout>, LocalStorage>,
    menu_trigger_id: StoredValue<Option<String>>,
    panel_trigger_id: StoredValue<Option<String>>,
    shortcuts_trigger_id: StoredValue<Option<String>>,
    /// Focus to restore after the shortcuts dialog when the element that had it has no id.
    shortcuts_return_el: StoredValue<Option<HtmlElement>, LocalStorage>,
    pub root_ref: NodeRef<leptos::html::Div>,
}

impl UiState {
    pub fn new(root_ref: NodeRef<leptos::html::Div>) -> Self {
        Self {
            osd_visible: RwSignal::new(true),
            focus_in_osd: RwSignal::new(false),
            pointer_down_in_chrome: RwSignal::new(false),
            tap_guard: RwSignal::new(false),
            active_menu: RwSignal::new(None),
            active_panel: RwSignal::new(None),
            stats_open: RwSignal::new(false),
            shortcuts_open: RwSignal::new(false),
            time_mode: RwSignal::new(TimeDisplayMode::Total),
            repeat_one: RwSignal::new(false),
            scrubbing: RwSignal::new(false),
            scrub_secs: RwSignal::new(None),
            kbd_seek_preview: RwSignal::new(None),
            seek_preview_active: RwSignal::new(false),
            seek_feedback: RwSignal::new(None),
            compact_viewport: RwSignal::new(is_compact_viewport()),
            announce_a: RwSignal::new(String::new()),
            announce_b: RwSignal::new(String::new()),
            announce_slot: StoredValue::new_local(Cell::new(false)),
            osd_seq: StoredValue::new_local(Cell::new(0)),
            osd_deadline_ms: StoredValue::new_local(Cell::new(0.0)),
            osd_timer_active: StoredValue::new_local(Cell::new(false)),
            feedback_seq: StoredValue::new_local(Cell::new(0)),
            kbd_preview_seq: StoredValue::new_local(Cell::new(0)),
            osd_timer: StoredValue::new_local(None),
            feedback_timer: StoredValue::new_local(None),
            focus_timer: StoredValue::new_local(None),
            rescue_timer: StoredValue::new_local(None),
            tap_guard_timer: StoredValue::new_local(None),
            focus_return_pending: StoredValue::new(false),
            kbd_preview_timer: StoredValue::new_local(None),
            menu_trigger_id: StoredValue::new(None),
            panel_trigger_id: StoredValue::new(None),
            shortcuts_trigger_id: StoredValue::new(None),
            shortcuts_return_el: StoredValue::new_local(None),
            root_ref,
        }
    }

    /// Drop and cancel every stored UI timer (called on surface unmount).
    pub fn clear_timers(&self) {
        let _ = self.osd_timer_active.try_with_value(|c| c.set(false));
        let _ = self.osd_timer.try_update_value(|slot| slot.take());
        let _ = self.feedback_timer.try_update_value(|slot| slot.take());
        let _ = self.focus_timer.try_update_value(|slot| slot.take());
        let _ = self.rescue_timer.try_update_value(|slot| slot.take());
        let _ = self.tap_guard_timer.try_update_value(|slot| slot.take());
        let _ = self.focus_return_pending.try_set_value(false);
        let _ = self.kbd_preview_timer.try_update_value(|slot| slot.take());
    }

    /// After a press on Skip or Up Next acted while the controls were hidden, the controls that
    /// appear (at once, if it seeks) would sit under the finger. For a moment they and the stage
    /// ignore taps, so the second tap of a double tap doesn't land on one of them.
    pub fn guard_taps_briefly(&self) {
        let ui = *self;
        set_if_changed(self.tap_guard, true);
        let timer = Timeout::new(TAP_GUARD_MS, move || {
            set_if_changed(ui.tap_guard, false);
        });
        let _ = self.tap_guard_timer.try_set_value(Some(timer));
    }

    /// Cancel any pending OSD auto-hide timer without changing visibility.
    pub fn cancel_osd_timer(&self) {
        let _ = self
            .osd_seq
            .try_with_value(|c| c.set(c.get().wrapping_add(1)));
        let _ = self.osd_timer_active.try_with_value(|c| c.set(false));
        let _ = self.osd_timer.try_update_value(|slot| slot.take());
    }

    /// Whether `panel` behaves as a modal dialog sheet (compact viewport, non-Chat).
    pub fn is_panel_modal(&self, panel: PlayerPanel) -> bool {
        self.compact_viewport.get() && panel != PlayerPanel::Chat
    }

    /// Untracked check for whether the currently open panel is modal.
    pub fn is_active_panel_modal_untracked(&self) -> bool {
        self.compact_viewport.try_get_untracked().unwrap_or(false)
            && self
                .active_panel
                .try_get_untracked()
                .flatten()
                .is_some_and(|p| p != PlayerPanel::Chat)
    }

    /// True when a modal overlay (menu, shortcuts modal, remote TV dialog, or compact modal sheet) is open.
    pub fn has_modal_overlay_untracked(&self) -> bool {
        self.active_menu.try_get_untracked().flatten().is_some()
            || self.shortcuts_open.try_get_untracked().unwrap_or(false)
            || self.is_active_panel_modal_untracked()
            || crate::remote::is_remote_dialog_open()
    }

    /// True while the player's chrome bars should stay visible during active media playback.
    ///
    /// Buffering behaves like Playing (spinner only, OSD not forced). Paused respects
    /// `osd_visible` so a stage tap can dismiss the OSD to inspect a clean frame. Docked side
    /// panels (wide panels and Chat) don't pin the OSD; compact modal sheets do, like menus.
    pub fn chrome_visible(&self, controller: PlayerController) -> bool {
        let status = controller.status.get();
        match status {
            PlayerStatus::Playing | PlayerStatus::Buffering | PlayerStatus::Paused => {
                self.osd_visible.get()
                    || self.active_menu.get().is_some()
                    || self.shortcuts_open.get()
                    || self
                        .active_panel
                        .get()
                        .is_some_and(|p| self.is_panel_modal(p))
                    || self.scrubbing.get()
                    || controller.seeking.get()
                    || self.focus_in_osd.get()
                    || self.pointer_down_in_chrome.get()
            }
            _ => true,
        }
    }

    pub fn chrome_visible_untracked(&self, controller: PlayerController) -> bool {
        let status = controller
            .status
            .try_get_untracked()
            .unwrap_or(PlayerStatus::Idle);
        match status {
            PlayerStatus::Playing | PlayerStatus::Buffering | PlayerStatus::Paused => {
                self.osd_visible.try_get_untracked().unwrap_or(false)
                    || self.active_menu.try_get_untracked().flatten().is_some()
                    || self.shortcuts_open.try_get_untracked().unwrap_or(false)
                    || self.is_active_panel_modal_untracked()
                    || self.scrubbing.try_get_untracked().unwrap_or(false)
                    || controller.seeking.try_get_untracked().unwrap_or(false)
                    || self.focus_in_osd.try_get_untracked().unwrap_or(false)
                    || self
                        .pointer_down_in_chrome
                        .try_get_untracked()
                        .unwrap_or(false)
            }
            _ => true,
        }
    }

    /// Reveal the OSD and extend the 3-second auto-hide deadline while playing or buffering.
    /// Timestamp-coalesced: allocates a `Timeout` only when no timer is currently armed.
    pub fn bump_osd(&self, controller: PlayerController) {
        set_if_changed(self.osd_visible, true);

        let is_active = matches!(
            controller.status.try_get_untracked(),
            Some(PlayerStatus::Playing | PlayerStatus::Buffering)
        );
        if !is_active {
            self.cancel_osd_timer();
            return;
        }

        let deadline = js_sys::Date::now() + f64::from(OSD_HIDE_DELAY_MS);
        let _ = self.osd_deadline_ms.try_with_value(|c| c.set(deadline));

        let already_armed = self
            .osd_timer_active
            .try_with_value(Cell::get)
            .unwrap_or(false);
        if already_armed {
            return;
        }
        self.arm_osd_timer(controller, OSD_HIDE_DELAY_MS);
    }

    fn arm_osd_timer(&self, controller: PlayerController, delay_ms: u32) {
        let next_seq = self
            .osd_seq
            .try_with_value(|c| {
                let n = c.get().wrapping_add(1);
                c.set(n);
                n
            })
            .unwrap_or(0);
        let _ = self.osd_timer_active.try_with_value(|c| c.set(true));

        let ui = *self;
        let timer = Timeout::new(delay_ms, move || {
            if ui.osd_seq.try_with_value(Cell::get) != Some(next_seq) {
                return;
            }
            let _ = ui.osd_timer_active.try_with_value(|c| c.set(false));

            let still_active = matches!(
                controller.status.try_get_untracked(),
                Some(PlayerStatus::Playing | PlayerStatus::Buffering)
            );
            if !still_active {
                return;
            }

            let remaining =
                ui.osd_deadline_ms.try_with_value(Cell::get).unwrap_or(0.0) - js_sys::Date::now();
            if remaining > 50.0 {
                let wait_ms = (remaining.ceil() as u32).clamp(50, OSD_HIDE_DELAY_MS);
                ui.arm_osd_timer(controller, wait_ms);
                return;
            }

            let pinned = ui.active_menu.try_get_untracked().flatten().is_some()
                || ui.shortcuts_open.try_get_untracked().unwrap_or(false)
                || ui.is_active_panel_modal_untracked()
                || ui.scrubbing.try_get_untracked().unwrap_or(false)
                || controller.seeking.try_get_untracked().unwrap_or(false)
                || ui.focus_in_osd.try_get_untracked().unwrap_or(false)
                || ui
                    .pointer_down_in_chrome
                    .try_get_untracked()
                    .unwrap_or(false);
            if !pinned {
                set_if_changed(ui.osd_visible, false);
            }
        });
        let _ = self.osd_timer.try_set_value(Some(timer));
    }

    /// Hide the OSD immediately during playback, buffering, or pause (when no modal overlay is open).
    pub fn hide_osd(&self, controller: PlayerController) {
        let status = controller.status.try_get_untracked();
        if matches!(
            status,
            Some(PlayerStatus::Playing | PlayerStatus::Buffering | PlayerStatus::Paused)
        ) && !self.has_modal_overlay_untracked()
        {
            self.cancel_osd_timer();
            set_if_changed(self.focus_in_osd, false);
            set_if_changed(self.pointer_down_in_chrome, false);
            set_if_changed(self.osd_visible, false);
        }
    }

    /// Toggle the OSD immediately (used for touch taps; works while paused too).
    pub fn toggle_osd(&self, controller: PlayerController) {
        let status = controller.status.try_get_untracked();
        if self.chrome_visible_untracked(controller)
            && matches!(
                status,
                Some(PlayerStatus::Playing | PlayerStatus::Buffering | PlayerStatus::Paused)
            )
            && !self.has_modal_overlay_untracked()
        {
            self.hide_osd(controller);
        } else {
            self.bump_osd(controller);
        }
    }

    /// Parent root menu when a nested submenu is open, or `None` at a root menu.
    pub fn menu_parent(&self) -> Option<PlayerMenu> {
        match self.active_menu.try_get_untracked().flatten()? {
            PlayerMenu::Subtitles(v) if v != SubtitlesView::Root => {
                Some(PlayerMenu::Subtitles(SubtitlesView::Root))
            }
            PlayerMenu::Settings(v) if v != SettingsView::Root => {
                Some(PlayerMenu::Settings(SettingsView::Root))
            }
            _ => None,
        }
    }

    /// Step back one submenu level if nested; returns `true` if handled.
    pub fn menu_step_back(&self) -> bool {
        if let Some(parent) = self.menu_parent() {
            let _ = self.active_menu.try_set(Some(parent));
            true
        } else {
            false
        }
    }

    /// Toggle an anchored menu popover, preserving the invoking trigger id for keyboard focus return.
    pub fn toggle_menu(
        &self,
        menu: PlayerMenu,
        trigger_id: &str,
        from_keyboard: bool,
        controller: PlayerController,
    ) {
        let cur = self.active_menu.try_get_untracked().flatten();
        let same = match (cur, menu) {
            (Some(a), b) if a == b => true,
            (Some(PlayerMenu::Subtitles(_)), PlayerMenu::Subtitles(SubtitlesView::Root)) => true,
            (Some(PlayerMenu::Settings(_)), PlayerMenu::Settings(SettingsView::Root)) => true,
            _ => false,
        };
        if same {
            self.close_menu_for(from_keyboard, Some(controller));
        } else {
            self.menu_trigger_id.set_value(Some(trigger_id.to_string()));
            // On compact viewports a menu and a modal sheet share screen space, so close the sheet.
            // Docked Chat stays open under the menu, keeping any unsent message.
            if self.is_active_panel_modal_untracked() {
                let _ = self.active_panel.try_set(None);
                self.panel_trigger_id.set_value(None);
            }
            self.drop_shortcuts_quietly();
            let _ = self.active_menu.try_set(Some(menu));
            self.bump_osd(controller);
        }
    }

    /// Toggle a side/bottom panel sheet, preserving the invoking trigger id for keyboard focus return.
    pub fn toggle_panel(
        &self,
        panel: PlayerPanel,
        trigger_id: &str,
        from_keyboard: bool,
        controller: PlayerController,
    ) {
        if self.active_panel.try_get_untracked().flatten() == Some(panel) {
            self.close_panel_for(from_keyboard, Some(controller));
        } else {
            self.panel_trigger_id
                .set_value(Some(trigger_id.to_string()));
            let _ = self.active_menu.try_set(None);
            self.drop_shortcuts_quietly();
            let _ = self.active_panel.try_set(Some(panel));
            self.bump_osd(controller);
        }
    }

    /// Close the shortcuts dialog without returning focus, dropping its saved return target.
    fn drop_shortcuts_quietly(&self) {
        let _ = self.shortcuts_open.try_set(false);
        self.shortcuts_trigger_id.set_value(None);
        self.shortcuts_return_el.set_value(None);
    }

    /// Open the keyboard shortcuts dialog from the keyboard. Closing it with the keyboard returns
    /// focus to whatever had it: found by id, or kept as the element itself when it has none (a
    /// list row or a Chat button in a docked panel).
    pub fn open_shortcuts_from_focus(&self, controller: PlayerController) {
        let doc = web_sys::window().and_then(|w| w.document());
        let active = doc
            .as_ref()
            .and_then(|d| d.active_element())
            .filter(|el| {
                doc.as_ref()
                    .and_then(|d| d.body())
                    .is_none_or(|body| !body.is_same_node(Some(el.as_ref())))
            })
            .and_then(|el| el.dyn_into::<HtmlElement>().ok());
        let id = active
            .as_ref()
            .map(|el| el.id())
            .filter(|id| !id.is_empty());
        self.open_shortcuts(id.as_deref(), controller);
        // Keep the element only when nothing with an id takes focus back: a menu or sheet that
        // just closed hands it to its own button, not to a row that no longer exists.
        if self.shortcuts_trigger_id.with_value(Option::is_none) {
            let without_id = active.filter(|el| el.id().is_empty());
            self.shortcuts_return_el.set_value(without_id);
        }
    }

    /// Open the keyboard shortcuts dialog (saving trigger focus if provided).
    ///
    /// An open menu or compact modal sheet closes first so two modal layers never stack; when
    /// the dialog was opened from the keyboard, focus then returns to that menu's or sheet's
    /// button.
    pub fn open_shortcuts(&self, trigger_id: Option<&str>, controller: PlayerController) {
        let closing_menu = self.active_menu.try_get_untracked().flatten().is_some();
        let closing_sheet = self.is_active_panel_modal_untracked();
        // Focus inside a menu or sheet that is about to close (or on its container) won't exist
        // when the dialog closes, so that layer's own button takes its place.
        let mut trigger = trigger_id
            .filter(|id| {
                !(closing_menu && element_is_within(id, "#mhp-active-menu"))
                    && !(closing_sheet && element_is_within(id, "#mhp-side-panel"))
            })
            .map(str::to_string);
        if closing_menu {
            let menu_trigger = self
                .menu_trigger_id
                .try_update_value(|slot| slot.take())
                .flatten();
            let _ = self.active_menu.try_set(None);
            trigger = trigger.or(menu_trigger);
        }
        if closing_sheet {
            let panel_trigger = self
                .panel_trigger_id
                .try_update_value(|slot| slot.take())
                .flatten();
            let _ = self.active_panel.try_set(None);
            trigger = trigger.or(panel_trigger);
        }
        self.shortcuts_trigger_id.set_value(trigger);
        self.shortcuts_return_el.set_value(None);
        let _ = self.shortcuts_open.try_set(true);
        self.bump_osd(controller);
    }

    fn finish_close(
        &self,
        trigger_slot: StoredValue<Option<String>>,
        return_el: Option<HtmlElement>,
        from_keyboard: bool,
        controller: Option<PlayerController>,
    ) {
        let trigger = trigger_slot.try_update_value(|slot| slot.take()).flatten();
        if from_keyboard {
            let _ = self.focus_return_pending.try_set_value(true);
            let ui = *self;
            let timer = Timeout::new(0, move || {
                if let Some(id) = trigger {
                    let from = active_element();
                    ui.return_focus_to_trigger(id, TRIGGER_FOCUS_RETRIES, from);
                    return;
                }
                let _ = ui.focus_return_pending.try_set_value(false);
                if let Some(el) = return_el.filter(|el| el.is_connected()) {
                    let _ = el.focus();
                }
                // Nothing to return to, or it's gone or hidden: don't strand focus on <body>.
                if focus_is_stranded() {
                    ui.focus_card_or_stage();
                }
            });
            let _ = self.focus_timer.try_set_value(Some(timer));
        } else {
            let _ = self.focus_timer.try_update_value(|slot| slot.take());
            let _ = self.focus_return_pending.try_set_value(false);
            set_if_changed(self.focus_in_osd, false);
            self.focus_stage();
        }
        // Re-arm the auto-hide timer: a dialog or menu pinned the OSD while it was open, and
        // focus landing on the stage doesn't bump it on its own.
        if let Some(ctrl) = controller {
            self.bump_osd(ctrl);
        }
    }

    /// Return keyboard focus to the trigger `id`. A docked panel that closes widens the dock over
    /// its 180 ms transition, and a narrow dock hides some buttons (Chapters) until it has, so
    /// while the trigger is in the DOM but hidden, try again for a few frames, unless a Tab or
    /// click has moved focus away from `from` (where it was when the return began) meanwhile.
    /// Once the trigger is gone, a card is up, or time's up, leave focus where it is if that's
    /// visible, else move it to a card's primary action or the stage.
    fn return_focus_to_trigger(self, id: String, attempts_left: u8, from: Option<Element>) {
        let trigger = web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.get_element_by_id(&id));
        // Only focus the trigger once it shows: focusing it inside a dock that is fading out
        // would flash a focus ring and announce a control that is going away.
        if let Some(el) = trigger.as_ref().filter(|el| is_rendered(el)) {
            if let Some(button) = el.dyn_ref::<HtmlElement>() {
                let _ = button.focus();
            }
            if active_element().is_some_and(|active| active.is_same_node(Some(el))) {
                let _ = self.focus_return_pending.try_set_value(false);
                return;
            }
        }
        if attempts_left == 0 || trigger.is_none() || self.card_is_up() {
            let _ = self.focus_return_pending.try_set_value(false);
            if focus_is_stranded() {
                self.focus_card_or_stage();
            }
            return;
        }
        let timer = Timeout::new(TRIGGER_FOCUS_RETRY_MS, move || {
            if focus_moved_from(from.as_ref()) {
                // A Tab or click moved focus meanwhile: leave it there.
                let _ = self.focus_return_pending.try_set_value(false);
            } else {
                self.return_focus_to_trigger(id, attempts_left - 1, from);
            }
        });
        let _ = self.focus_timer.try_set_value(Some(timer));
    }

    /// Whether the resume, autoplay, end, or error card is showing.
    fn card_is_up(&self) -> bool {
        self.root_ref
            .try_get_untracked()
            .flatten()
            .and_then(|root| root.query_selector(CARD_PRIMARY_SELECTOR).ok().flatten())
            .is_some()
    }

    /// Close the active menu without disturbing a wide docked panel.
    pub fn close_menu_for(&self, from_keyboard: bool, controller: Option<PlayerController>) {
        if self.active_menu.try_get_untracked().flatten().is_none() {
            return;
        }
        let _ = self.active_menu.try_set(None);
        self.finish_close(self.menu_trigger_id, None, from_keyboard, controller);
    }

    /// Close the active side/bottom panel.
    pub fn close_panel_for(&self, from_keyboard: bool, controller: Option<PlayerController>) {
        if self.active_panel.try_get_untracked().flatten().is_none() {
            return;
        }
        let _ = self.active_panel.try_set(None);
        self.finish_close(self.panel_trigger_id, None, from_keyboard, controller);
    }

    /// Close the keyboard shortcuts modal.
    pub fn close_shortcuts_for(&self, from_keyboard: bool, controller: Option<PlayerController>) {
        if !self.shortcuts_open.try_get_untracked().unwrap_or(false) {
            return;
        }
        let _ = self.shortcuts_open.try_set(false);
        let return_el = self
            .shortcuts_return_el
            .try_update_value(|slot| slot.take())
            .flatten();
        self.finish_close(
            self.shortcuts_trigger_id,
            return_el,
            from_keyboard,
            controller,
        );
    }

    /// Dismiss open modal overlays without pulling focus onto a control bar button.
    /// Keeps docked non-modal panels (such as Chat on wide/landscape) open.
    pub fn dismiss_modal_overlays_quietly(&self) {
        let _ = self.active_menu.try_set(None);
        let _ = self.shortcuts_open.try_set(false);
        let _ = self.menu_trigger_id.try_set_value(None);
        let _ = self.shortcuts_trigger_id.try_set_value(None);
        let _ = self.shortcuts_return_el.try_set_value(None);
        if self.is_active_panel_modal_untracked() {
            let _ = self.active_panel.try_set(None);
            let _ = self.panel_trigger_id.try_set_value(None);
        }
    }

    /// Dismiss every overlay (menus, panels, shortcuts) on full-stage takeover states.
    pub fn dismiss_overlays_quietly(&self) {
        let _ = self.active_menu.try_set(None);
        let _ = self.active_panel.try_set(None);
        let _ = self.shortcuts_open.try_set(false);
        let _ = self.menu_trigger_id.try_set_value(None);
        self.panel_trigger_id.set_value(None);
        self.shortcuts_trigger_id.set_value(None);
        self.shortcuts_return_el.set_value(None);
    }

    /// Show the seek-bar trickplay/chapter tooltip briefly after a keyboard seek.
    pub fn show_seek_preview(&self, secs: f64) {
        if !secs.is_finite() {
            return;
        }
        let seq = self
            .kbd_preview_seq
            .try_with_value(|c| {
                let n = c.get().wrapping_add(1);
                c.set(n);
                n
            })
            .unwrap_or(0);
        let _ = self.kbd_seek_preview.try_set(Some(secs.max(0.0)));
        let ui = *self;
        let timer = Timeout::new(KBD_PREVIEW_CLEAR_DELAY_MS, move || {
            if ui.kbd_preview_seq.try_with_value(Cell::get) == Some(seq) {
                let _ = ui.kbd_seek_preview.try_set(None);
            }
        });
        let _ = self.kbd_preview_timer.try_set_value(Some(timer));
    }

    /// Clear any active keyboard seek preview tooltip (no-ops when already empty).
    pub fn clear_seek_preview(&self) {
        if self.kbd_seek_preview.try_with_untracked(Option::is_none) == Some(true) {
            return;
        }
        let _ = self
            .kbd_preview_seq
            .try_with_value(|c| c.set(c.get().wrapping_add(1)));
        let _ = self.kbd_preview_timer.try_update_value(|slot| slot.take());
        let _ = self.kbd_seek_preview.try_set(None);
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
            .try_with_value(|c| {
                let n = c.get().wrapping_add(1);
                c.set(n);
                n
            })
            .unwrap_or(0);
        let _ = self.seek_feedback.try_set(Some(SeekFeedback {
            id: seq,
            side,
            label,
            ripple,
            delta_secs,
        }));
        let ui = *self;
        let timer = Timeout::new(FEEDBACK_CLEAR_DELAY_MS, move || {
            if ui.feedback_seq.try_with_value(Cell::get) == Some(seq) {
                let _ = ui.seek_feedback.try_set(None);
            }
        });
        let _ = self.feedback_timer.try_set_value(Some(timer));
    }

    /// Push a polite screen-reader announcement, alternating nodes so repeated strings re-announce.
    pub fn announce(&self, message: impl Into<String>) {
        let msg = message.into();
        let use_b = self
            .announce_slot
            .try_with_value(|c| {
                let cur = c.get();
                c.set(!cur);
                cur
            })
            .unwrap_or(false);
        if use_b {
            let _ = self.announce_a.try_set(String::new());
            let _ = self.announce_b.try_set(msg);
        } else {
            let _ = self.announce_b.try_set(String::new());
            let _ = self.announce_a.try_set(msg);
        }
    }

    pub fn focus_stage(&self) {
        if let Some(root) = self.root_ref.try_get_untracked().flatten() {
            let _ = root.focus();
        }
    }

    /// Once the DOM has settled, move focus off `<body>` or a hidden button if it was stranded
    /// there (a card's focused button went away with the card, or a focused control hid), and
    /// re-arm the OSD auto-hide that focus in the chrome was pinning. A keyboard close that is
    /// still returning focus to its trigger is left to finish (it falls back on its own).
    pub fn rescue_focus_soon(&self, controller: PlayerController) {
        let ui = *self;
        let timer = Timeout::new(0, move || {
            if ui.focus_return_pending.try_get_value().unwrap_or(false) {
                return;
            }
            if focus_is_stranded() {
                // Re-arm the auto-hide only if focus in the controls was holding them up. Focus
                // that was never in the player (still on <body> since it opened) doesn't raise them.
                let was_pinned = ui.focus_in_osd.try_get_untracked().unwrap_or(false);
                ui.focus_card_or_stage();
                if was_pinned {
                    ui.bump_osd(controller);
                }
            }
        });
        let _ = self.rescue_timer.try_set_value(Some(timer));
    }

    /// Focus the primary action of the resume, autoplay, end, or error card if one is up,
    /// otherwise the player root (so Space and the arrow keys keep working). Focus leaves the
    /// chrome either way, so it no longer pins the OSD (a removed or hidden button sends no
    /// focusout to clear that).
    pub fn focus_card_or_stage(&self) {
        let Some(root) = self.root_ref.try_get_untracked().flatten() else {
            return;
        };
        set_if_changed(self.focus_in_osd, false);
        let primary = root
            .query_selector(CARD_PRIMARY_SELECTOR)
            .ok()
            .flatten()
            .and_then(|el| el.dyn_into::<HtmlElement>().ok());
        match primary {
            Some(button) => {
                let _ = button.focus();
            }
            None => {
                let _ = root.focus();
            }
        }
    }
}

/// How long the controls and the stage ignore taps after `guard_taps_briefly`: longer than a
/// double tap (290 ms).
const TAP_GUARD_MS: u32 = 400;

/// Retries (every `TRIGGER_FOCUS_RETRY_MS`) while a closed panel's trigger waits for the dock's
/// 180 ms width transition to show it again.
const TRIGGER_FOCUS_RETRIES: u8 = 8;
const TRIGGER_FOCUS_RETRY_MS: u32 = 40;

/// Each card's primary action, in the order the cards can appear.
const CARD_PRIMARY_SELECTOR: &str = "#mhp-btn-resume, #mhp-btn-autoplay-play, #mhp-btn-end-next, \
     #mhp-btn-watch-again, #mhp-btn-retry, #mhp-btn-error-back";

/// Whether the element with `id` matches `container` or sits inside it.
fn element_is_within(id: &str, container: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
        .and_then(|el| el.closest(container).ok().flatten())
        .is_some()
}

pub(super) fn active_element() -> Option<Element> {
    web_sys::window()?.document()?.active_element()
}

/// Whether `el` is rendered and visible. Reading its box flushes layout, so a button that CSS just
/// hid (`display: none`, `visibility: hidden`, or a hidden dock or centre row) reads as hidden
/// even though the browser hasn't moved focus off it yet.
pub(super) fn is_rendered(el: &Element) -> bool {
    if el
        .closest(".mh-player-chrome--inactive, .mh-player-center-row--inactive")
        .ok()
        .flatten()
        .is_some()
    {
        return false;
    }
    let rect = el.get_bounding_client_rect();
    if rect.width() == 0.0 && rect.height() == 0.0 {
        return false;
    }
    web_sys::window()
        .and_then(|w| w.get_computed_style(el).ok().flatten())
        .and_then(|style| style.get_property_value("visibility").ok())
        .is_none_or(|visibility| visibility != "hidden")
}

/// Whether keyboard focus has fallen back to `<body>`, or sits on an element that is now hidden
/// before the browser has moved it off.
fn focus_is_stranded() -> bool {
    if focus_is_lost() {
        return true;
    }
    active_element().is_some_and(|el| !is_rendered(&el))
}

/// Whether focus now sits on a visible element other than `from`: a Tab or click moved it.
fn focus_moved_from(from: Option<&Element>) -> bool {
    if focus_is_lost() {
        return false;
    }
    active_element().is_some_and(|el| {
        !from.is_some_and(|f| f.is_same_node(Some(el.as_ref()))) && is_rendered(&el)
    })
}

/// Whether keyboard focus has fallen back to `<body>` because its element was removed or hidden.
pub fn focus_is_lost() -> bool {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    match doc.active_element() {
        None => true,
        Some(active) => doc
            .body()
            .is_some_and(|body| body.is_same_node(Some(active.as_ref()))),
    }
}

/// Exit fullscreen and Picture-in-Picture if either is active before leaving `/watch`.
pub(crate) fn leave_media_modes(controller: PlayerController) {
    if controller.fullscreen.try_get_untracked().unwrap_or(false) {
        controller.toggle_fullscreen();
    }
    if controller.pip.try_get_untracked().unwrap_or(false) {
        controller.toggle_pip();
    }
}

/// Exit `/watch`, leaving fullscreen and PiP via the controller first when active.
pub fn exit_watch(controller: PlayerController) {
    leave_media_modes(controller);
    crate::shell::navigate_back_from_watch(crate::app());
}

/// Whether the current viewport is in the Compact layout class (`< 960px` wide OR `<= 520px` tall).
/// Matches CSS `@media (max-width: 959px), (max-height: 520px)` exactly.
pub fn is_compact_viewport() -> bool {
    web_sys::window()
        .and_then(|w| {
            w.match_media("(max-width: 959px), (max-height: 520px)")
                .ok()
                .flatten()
        })
        .is_some_and(|mql| mql.matches())
}

/// Whether the primary input is a hover-capable fine pointer (desktop mouse/trackpad).
pub fn is_desktop_pointer() -> bool {
    web_sys::window()
        .and_then(|w| {
            w.match_media("(hover: hover) and (pointer: fine)")
                .ok()
                .flatten()
        })
        .is_some_and(|mql| mql.matches())
}

/// Whether sheets currently present as portrait bottom sheets (vertical swipe-to-dismiss enabled).
pub fn is_portrait_bottom_sheet() -> bool {
    web_sys::window()
        .and_then(|w| {
            w.match_media("(max-width: 959px) and (orientation: portrait)")
                .ok()
                .flatten()
        })
        .is_some_and(|mql| mql.matches())
}

/// True when `el` matches `:focus-visible` (keyboard focus rather than mouse/touch click).
pub fn element_is_focus_visible(el: &Element) -> bool {
    el.matches(":focus-visible").unwrap_or(false)
}

/// True when the currently focused DOM element matches `:focus-visible`.
pub fn active_element_is_focus_visible() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .is_some_and(|el| element_is_focus_visible(&el))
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
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let items = tab_stops(container, active.as_ref());
    if items.is_empty() {
        ev.prevent_default();
        return;
    }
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

/// Focusable elements in Tab order, with each `role="menu"` list of `menuitemradio` rows (the
/// subtitle, audio, quality, speed... choices) collapsed to one stop: the focused row, else the
/// checked one, else the first. Tab moves past a long track list; the arrow keys move within it.
fn tab_stops(container: &Element, active: Option<&Element>) -> Vec<HtmlElement> {
    let all = collect_visible(container, FOCUSABLE_SELECTOR);
    let radio_group = |el: &HtmlElement| -> Option<Element> {
        let el: &Element = el.as_ref();
        if el.get_attribute("role").as_deref() != Some("menuitemradio") {
            return None;
        }
        el.closest("[role='menu']").ok().flatten()
    };
    let mut out = Vec::with_capacity(all.len());
    let mut seen: Vec<Element> = Vec::new();
    for el in &all {
        let Some(group) = radio_group(el) else {
            out.push(el.clone());
            continue;
        };
        if seen.iter().any(|g| g.is_same_node(Some(group.as_ref()))) {
            continue;
        }
        let rows: Vec<&HtmlElement> = all
            .iter()
            .filter(|row| radio_group(row).is_some_and(|g| g.is_same_node(Some(group.as_ref()))))
            .collect();
        let pick = rows
            .iter()
            .find(|row| active.is_some_and(|a| row.as_ref() as &Element == a))
            .or_else(|| {
                rows.iter().find(|row| {
                    (row.as_ref() as &Element)
                        .get_attribute("aria-checked")
                        .as_deref()
                        == Some("true")
                })
            })
            .or(rows.first());
        if let Some(row) = pick {
            out.push((*row).clone());
        }
        seen.push(group);
    }
    out
}

/// Support WAI-ARIA vertical arrow / Home / End focus movement inside menu lists.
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

/// Handle horizontal `ArrowLeft`/`ArrowRight` navigation inside a `role="radiogroup"`.
/// Returns `true` when focus sits inside a radiogroup and the event was consumed (so callers
/// will not leave the submenu on `ArrowLeft`).
pub fn handle_radiogroup_arrow_keys(ev: &KeyboardEvent) -> bool {
    let key = ev.key();
    if !matches!(key.as_str(), "ArrowLeft" | "ArrowRight") {
        return false;
    }
    let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
        return false;
    };
    let Ok(Some(group)) = target.closest("[role='radiogroup']") else {
        return false;
    };
    let radios = collect_visible(&group, "[role='radio']:not([disabled])");
    if radios.is_empty() {
        return true;
    }
    let active = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element());
    let cur = active
        .as_ref()
        .and_then(|act| radios.iter().position(|el| el.as_ref() as &Element == act));
    let next_idx = if key == "ArrowRight" {
        cur.map_or(0, |i| (i + 1) % radios.len())
    } else {
        cur.map_or(radios.len() - 1, |i| {
            if i == 0 {
                radios.len() - 1
            } else {
                i - 1
            }
        })
    };
    ev.prevent_default();
    let _ = radios[next_idx].focus();
    radios[next_idx].click();
    true
}

fn first_visible(container: &Element, selector: &str) -> Option<HtmlElement> {
    let list = container.query_selector_all(selector).ok()?;
    for idx in 0..list.length() {
        let Some(node) = list.item(idx) else {
            continue;
        };
        let Ok(html) = node.dyn_into::<HtmlElement>() else {
            continue;
        };
        let rect = html.get_bounding_client_rect();
        if rect.width() > 0.0 || rect.height() > 0.0 {
            return Some(html);
        }
    }
    None
}

/// Move focus to the preferred element inside a freshly mounted menu or dialog container.
pub fn focus_initial_in(container: &Element, prefer_selector: Option<&str>) {
    if let Some(sel) = prefer_selector {
        if let Some(first) = first_visible(container, sel) {
            let _ = first.focus();
            return;
        }
    }
    if let Some(first) = first_visible(container, FOCUSABLE_SELECTOR) {
        let _ = first.focus();
    }
}
