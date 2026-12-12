//! Text-subtitle overlay rendered strictly as text nodes with user appearance preferences.

use leptos::prelude::*;
use mchub_models::MediaSegmentKind;

use crate::player::{
    PlayerController, PlayerStatus, SubtitleAppearance, SubtitleBackground, SubtitleColor,
    SubtitleEdge, SubtitleFont, SubtitlePosition, SubtitleSize, UpNextReason,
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

/// With `Background::None`, outline is always enforced so text stays legible on bright frames.
pub fn effective_edge(app: SubtitleAppearance) -> SubtitleEdge {
    if app.background == SubtitleBackground::None {
        SubtitleEdge::Outline
    } else {
        app.edge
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

    let upnext_visible = Memo::new(move |_| {
        !ui.repeat_one.get()
            && ui.active_menu.get().is_none()
            && controller.status.get() != PlayerStatus::Ended
            && controller.up_next.with(|u| {
                u.as_ref()
                    .is_some_and(|st| st.reason != UpNextReason::Ended)
            })
    });

    let skip_visible = Memo::new(move |_| {
        if ui.active_menu.get().is_some()
            || !matches!(
                controller.status.get(),
                PlayerStatus::Playing | PlayerStatus::Paused | PlayerStatus::Buffering
            )
        {
            return false;
        }
        let has_upnext = upnext_visible.get();
        controller.active_segment.with(|seg| {
            seg.as_ref()
                .is_some_and(|s| !(s.kind == MediaSegmentKind::Outro && has_upnext))
        })
    });

    // Read subtitle appearance once through a Memo so unrelated pref changes (e.g. volume)
    // never trigger cue re-renders and individual cue lines hold no per-attribute subscriptions.
    let appearance = Memo::new(move |_| controller.prefs.with(|p| p.subtitle_appearance));

    let secondary_cues = Memo::new(move |_| {
        let app = appearance.get();
        controller.secondary_cues.with(|list| {
            list.iter()
                .cloned()
                .map(|cue| (cue, app))
                .collect::<Vec<_>>()
        })
    });

    let primary_cues = Memo::new(move |_| {
        let app = appearance.get();
        controller.active_cues.with(|list| {
            list.iter()
                .cloned()
                .map(|cue| (cue, app))
                .collect::<Vec<_>>()
        })
    });

    view! {
        <Show when=move || has_cues.get()>
            <div
                class="mh-player-cues"
                aria-hidden="true"
                data-pos=move || position_attr(appearance.get().position)
                data-osd-visible=move || ui.chrome_visible(controller).to_string()
                data-has-panel=move || ui.active_panel.get().is_some().to_string()
                data-has-upnext=move || upnext_visible.get().to_string()
                data-has-skip=move || skip_visible.get().to_string()
            >
                <div class="mh-player-cues-stack mh-player-cues-stack--secondary">
                    <For
                        each=move || secondary_cues.get()
                        key=|(cue, app)| {
                            (
                                cue.id.clone(),
                                cue.start_secs.to_bits(),
                                cue.text.clone(),
                                size_attr(app.size),
                                color_attr(app.color),
                                bg_attr(app.background),
                                edge_attr(effective_edge(*app)),
                                font_attr(app.font),
                            )
                        }
                        let:item
                    >
                        {
                            let (cue, app) = item;
                            view! {
                                <p
                                    class="mh-player-cue-line mh-player-cue-line--secondary"
                                    data-size=size_attr(app.size)
                                    data-color=color_attr(app.color)
                                    data-bg=bg_attr(app.background)
                                    data-edge=edge_attr(effective_edge(app))
                                    data-font=font_attr(app.font)
                                >
                                    {cue.text}
                                </p>
                            }
                        }
                    </For>
                </div>
                <div class="mh-player-cues-stack mh-player-cues-stack--primary">
                    <For
                        each=move || primary_cues.get()
                        key=|(cue, app)| {
                            (
                                cue.id.clone(),
                                cue.start_secs.to_bits(),
                                cue.text.clone(),
                                size_attr(app.size),
                                color_attr(app.color),
                                bg_attr(app.background),
                                edge_attr(effective_edge(*app)),
                                font_attr(app.font),
                            )
                        }
                        let:item
                    >
                        {
                            let (cue, app) = item;
                            view! {
                                <p
                                    class="mh-player-cue-line"
                                    data-size=size_attr(app.size)
                                    data-color=color_attr(app.color)
                                    data-bg=bg_attr(app.background)
                                    data-edge=edge_attr(effective_edge(app))
                                    data-font=font_attr(app.font)
                                >
                                    {cue.text}
                                </p>
                            }
                        }
                    </For>
                </div>
            </div>
        </Show>
    }
}
