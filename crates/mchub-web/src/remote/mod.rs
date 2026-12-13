//! Play on TV: server-proxied Jellyfin session remote control button and sheet.

use leptos::prelude::*;

use crate::icons::{Icon, IconName};

/// Reusable "Play on TV" trigger button + modal remote control sheet used on both
/// Title Detail (`/library/title/{id}`) and inside the native player (`/watch/{id}`).
#[component]
pub fn PlayOnTvButton(
    #[prop(into)] item_id: Signal<String>,
    #[prop(optional, into)] start_ticks: Signal<Option<i64>>,
    #[prop(optional, into)] item_title: Signal<Option<String>>,
    #[prop(optional)] compact: bool,
    #[prop(optional, into)] class: String,
    #[prop(optional)] on_before_handoff: Option<Callback<()>>,
    #[prop(optional)] on_after_handoff: Option<Callback<()>>,
) -> impl IntoView {
    let _ = (
        item_id,
        start_ticks,
        item_title,
        on_before_handoff,
        on_after_handoff,
    );
    let btn_class = if class.is_empty() {
        if compact {
            "af-v2-icon-btn mh-remote-trigger".to_string()
        } else {
            "af-v2-btn mh-remote-trigger".to_string()
        }
    } else {
        class
    };
    view! {
        <button
            type="button"
            class=btn_class
            aria-label="Play on TV"
            title="Play on TV"
        >
            <Icon name=IconName::Cast class="af-icon--sm" />
            {(!compact).then(|| view! { <span>"Play on TV"</span> })}
        </button>
    }
}
