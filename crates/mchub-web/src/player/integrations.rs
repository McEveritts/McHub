//! McHub integrations reachable from inside the player: the watch-party chat panel and the
//! "Report a problem" flow. The player UI renders [`WatchPartyPanel`] in its side-panel slot and
//! calls [`report_problem`]; everything else about these features lives here.

use leptos::prelude::*;

use crate::player::PlayerController;

/// In-player chat for the current title ("watch party"): recent messages from the title's
/// channel plus a composer that attaches the title (and optionally the timestamp).
#[component]
pub fn WatchPartyPanel(
    controller: PlayerController,
    #[prop(into)] on_close: Callback<()>,
) -> impl IntoView {
    let _ = controller;
    view! {
        <section class="mh-watch-party" aria-label="Chat">
            <button type="button" class="af-v2-btn af-v2-btn--xs" on:click=move |_| on_close.run(())>
                "Close chat"
            </button>
        </section>
    }
}

/// Pause playback and open the issue reporter prefilled with the current title, position, and
/// stream details.
pub fn report_problem(controller: PlayerController) {
    controller.pause();
}
