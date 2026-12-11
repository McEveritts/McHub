//! Player UI. Reads [`PlayerController`] signals and calls its commands; never touches the
//! `<video>` element or the JS bridge directly. This placeholder only renders the media surface
//! and a minimal status line; the full OSD replaces it.

use leptos::prelude::*;

use crate::player::{PlayerController, PlayerDom, PlayerStatus};

#[component]
pub fn PlayerSurface(controller: PlayerController) -> impl IntoView {
    let root_ref = NodeRef::<leptos::html::Div>::new();
    let video_ref = NodeRef::<leptos::html::Video>::new();
    let ass_ref = NodeRef::<leptos::html::Canvas>::new();
    let bitmap_ref = NodeRef::<leptos::html::Canvas>::new();

    Effect::new(move |attached: Option<bool>| {
        if attached == Some(true) {
            return true;
        }
        match (
            root_ref.get(),
            video_ref.get(),
            ass_ref.get(),
            bitmap_ref.get(),
        ) {
            (Some(root), Some(video), Some(ass_canvas), Some(bitmap_canvas)) => {
                controller.attach(PlayerDom {
                    root: root.into(),
                    video,
                    ass_canvas,
                    bitmap_canvas,
                });
                true
            }
            _ => false,
        }
    });

    let title = move || {
        controller
            .item
            .with(|item| item.as_ref().map(|i| i.item.title.clone()))
            .unwrap_or_default()
    };
    let status = move || format!("{:?}", controller.status.get());
    let position = move || format!("{:.1}s", controller.position_secs.get());

    view! {
        <div class="mh-player" node_ref=root_ref>
            <video class="mh-player-video" node_ref=video_ref playsinline=true></video>
            <canvas class="mh-player-ass" node_ref=ass_ref aria-hidden="true"></canvas>
            <canvas class="mh-player-bitmap" node_ref=bitmap_ref aria-hidden="true"></canvas>
            <div class="mh-player-osd">
                <span>{title}</span>
                <span>{status}</span>
                <span>{position}</span>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--xs"
                    on:click=move |_| controller.toggle_play()
                >
                    {move || {
                        if controller.status.get() == PlayerStatus::Playing {
                            "Pause"
                        } else {
                            "Play"
                        }
                    }}
                </button>
            </div>
        </div>
    }
}
