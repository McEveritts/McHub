//! Text-subtitle overlay rendered strictly as text nodes with user appearance preferences.

use leptos::prelude::*;

use crate::player::{
    PlayerController, PlayerStatus, SubtitleBackground, SubtitleColor, SubtitleEdge, SubtitleFont,
    SubtitlePosition, SubtitleSize,
};

use super::state::UiState;

pub fn size_attr(size: SubtitleSize) -> &'static str {
    match size {
        SubtitleSize::Small => "small",
        SubtitleSize::Normal => "normal",
        SubtitleSize::Large => "large",
        SubtitleSize::ExtraLarge => "xlarge",
    }
}

pub fn color_attr(color: SubtitleColor) -> &'static str {
    match color {
        SubtitleColor::White => "white",
        SubtitleColor::Yellow => "yellow",
        SubtitleColor::Cyan => "cyan",
        SubtitleColor::Green => "green",
    }
}

pub fn bg_attr(bg: SubtitleBackground) -> &'static str {
    match bg {
        SubtitleBackground::None => "none",
        SubtitleBackground::Translucent => "translucent",
        SubtitleBackground::Opaque => "opaque",
    }
}

pub fn edge_attr(edge: SubtitleEdge) -> &'static str {
    match edge {
        SubtitleEdge::None => "none",
        SubtitleEdge::Outline => "outline",
    }
}

pub fn position_attr(position: SubtitlePosition) -> &'static str {
    match position {
        SubtitlePosition::Bottom => "bottom",
        SubtitlePosition::Raised => "raised",
        SubtitlePosition::Top => "top",
    }
}

pub fn font_attr(font: SubtitleFont) -> &'static str {
    match font {
        SubtitleFont::Sans => "sans",
        SubtitleFont::Serif => "serif",
        SubtitleFont::Mono => "mono",
    }
}

#[component]
pub fn SubtitleOverlay(controller: PlayerController, ui: UiState) -> impl IntoView {
    let has_cues = Memo::new(move |_| {
        let status = controller.status.get();
        if matches!(
            status,
            PlayerStatus::AwaitingStart | PlayerStatus::Error | PlayerStatus::Ended
        ) {
            return false;
        }
        controller.active_cues.with(|c| !c.is_empty())
            || controller.secondary_cues.with(|c| !c.is_empty())
    });

    view! {
        <Show when=move || has_cues.get()>
            <div
                class="mh-player-cues"
                aria-hidden="true"
                data-pos=move || position_attr(controller.prefs.get().subtitle_appearance.position)
                data-osd-visible=move || ui.chrome_visible(controller).to_string()
                data-has-panel=move || ui.active_panel.get().is_some().to_string()
            >
                <div class="mh-player-cues-stack mh-player-cues-stack--secondary">
                    <For
                        each=move || controller.secondary_cues.get()
                        key=|cue| format!("{}:{}:{}", cue.id, cue.start_secs.to_bits(), cue.text)
                        let:cue
                    >
                        <p
                            class="mh-player-cue-line mh-player-cue-line--secondary"
                            data-size=move || size_attr(controller.prefs.get().subtitle_appearance.size)
                            data-color=move || color_attr(controller.prefs.get().subtitle_appearance.color)
                            data-bg=move || bg_attr(controller.prefs.get().subtitle_appearance.background)
                            data-edge=move || edge_attr(controller.prefs.get().subtitle_appearance.edge)
                            data-font=move || font_attr(controller.prefs.get().subtitle_appearance.font)
                        >
                            {cue.text}
                        </p>
                    </For>
                </div>
                <div class="mh-player-cues-stack mh-player-cues-stack--primary">
                    <For
                        each=move || controller.active_cues.get()
                        key=|cue| format!("{}:{}:{}", cue.id, cue.start_secs.to_bits(), cue.text)
                        let:cue
                    >
                        <p
                            class="mh-player-cue-line"
                            data-size=move || size_attr(controller.prefs.get().subtitle_appearance.size)
                            data-color=move || color_attr(controller.prefs.get().subtitle_appearance.color)
                            data-bg=move || bg_attr(controller.prefs.get().subtitle_appearance.background)
                            data-edge=move || edge_attr(controller.prefs.get().subtitle_appearance.edge)
                            data-font=move || font_attr(controller.prefs.get().subtitle_appearance.font)
                        >
                            {cue.text}
                        </p>
                    </For>
                </div>
            </div>
        </Show>
    }
}
