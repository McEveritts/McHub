//! Synchronized Watch Party (SyncPlay) client controller, top-bar trigger, and panel.

use leptos::prelude::*;

use crate::player::PlayerController;

#[derive(Clone, Copy)]
pub struct SyncPlayUiHandle {
    pub panel_open: RwSignal<bool>,
    pub room_code: RwSignal<Option<String>>,
    pub participant_count: RwSignal<usize>,
    pub connected: RwSignal<bool>,
}

impl SyncPlayUiHandle {
    pub fn new() -> Self {
        Self {
            panel_open: RwSignal::new(false),
            room_code: RwSignal::new(None),
            participant_count: RwSignal::new(0),
            connected: RwSignal::new(false),
        }
    }
}

impl Default for SyncPlayUiHandle {
    fn default() -> Self {
        Self::new()
    }
}

#[component]
pub fn SyncPlayTopButton() -> impl IntoView {
    view! { <></> }
}

#[component]
pub fn SyncPlayBar(controller: PlayerController) -> impl IntoView {
    let _ = controller;
    view! { <></> }
}
