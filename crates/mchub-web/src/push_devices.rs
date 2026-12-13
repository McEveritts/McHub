//! Account Notification Settings → Registered Web Push devices panel.

use leptos::prelude::*;

#[component]
pub fn PushDevicesPanel(open: RwSignal<bool>, push_subscribed: RwSignal<bool>) -> impl IntoView {
    let _ = (open, push_subscribed);
    view! { <></> }
}
