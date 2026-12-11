//! Anchored menus for subtitles, audio tracks, and nested playback settings.

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{
    MediaSegmentKind, SubtitleRenderer, PLAYER_PLAYBACK_RATES, PLAYER_QUALITY_PRESETS,
};
use web_sys::KeyboardEvent;

use crate::icons::{Icon, IconName};
use crate::player::{
    AspectMode, PlayerController, QualityPreference, SegmentAction, SubtitleAppearance,
    SubtitleBackground, SubtitleColor, SubtitleEdge, SubtitleFont, SubtitlePosition, SubtitleSize,
};

use super::format::{
    aspect_hint, aspect_label, format_bitrate, format_bitrate_f64, format_offset,
    format_rate_label, quality_summary, segment_action_label, segment_kind_label,
    subtitle_renderer_badge, MINUS,
};
use super::state::{
    focus_initial_in, handle_menu_arrow_keys, trap_tab_focus, PlayerMenu, SettingsView, UiState,
};
use super::subtitles::{bg_attr, color_attr, edge_attr, font_attr, size_attr};

fn menu_aria_label(menu: PlayerMenu) -> &'static str {
    match menu {
        PlayerMenu::Subtitles => "Subtitles",
        PlayerMenu::Audio => "Audio track",
        PlayerMenu::Settings(SettingsView::Root) => "Playback settings",
        PlayerMenu::Settings(SettingsView::Quality) => "Quality settings",
        PlayerMenu::Settings(SettingsView::Speed) => "Playback speed",
        PlayerMenu::Settings(SettingsView::Aspect) => "Aspect ratio",
        PlayerMenu::Settings(SettingsView::SubtitleStyle) => "Subtitle appearance",
        PlayerMenu::Settings(SettingsView::SubtitleOffset) => "Subtitle timing offset",
        PlayerMenu::Settings(SettingsView::SecondarySubtitle) => "Secondary subtitle",
        PlayerMenu::Settings(SettingsView::Version) => "Video version",
        PlayerMenu::Settings(SettingsView::Segments) => "Skip segment behaviour",
    }
}

#[component]
fn SubmenuHeader(title: &'static str, on_back: Callback<()>, ui: UiState) -> impl IntoView {
    view! {
        <div class="mh-player-menu-head mh-player-menu-head--sub">
            <button
                type="button"
                class="mh-player-menu-back"
                aria-label="Back to settings"
                on:click=move |_| on_back.run(())
            >
                <Icon name=IconName::ChevronLeft class="af-icon--sm" />
                <span>{title}</span>
            </button>
            <button
                type="button"
                class="mh-player-menu-close"
                aria-label="Close menu"
                on:click=move |_| ui.close_overlays()
            >
                <Icon name=IconName::X class="af-icon--sm" />
            </button>
        </div>
    }
}

#[component]
fn SubtitlesMenu(controller: PlayerController, ui: UiState) -> impl IntoView {
    let tracks = move || {
        controller.session.with(|s| {
            s.as_ref()
                .map(|x| x.subtitle_tracks.clone())
                .unwrap_or_default()
        })
    };
    let selected = move || controller.selected_subtitle.get();
    let has_text_tracks = move || {
        tracks()
            .iter()
            .any(|t| t.renderer == SubtitleRenderer::Text)
    };
    let offset_label = move || format_offset(controller.subtitle_offset_secs.get());

    view! {
        <div class="mh-player-menu-head">
            <span class="mh-player-menu-title">"Subtitles"</span>
            <div class="mh-player-menu-head-actions">
                <button
                    type="button"
                    class="mh-player-menu-link"
                    on:click=move |_| {
                        ui.active_menu
                            .set(Some(PlayerMenu::Settings(SettingsView::SubtitleStyle)));
                    }
                >
                    "Style"
                </button>
                <button
                    type="button"
                    class="mh-player-menu-close"
                    aria-label="Close subtitles menu"
                    on:click=move |_| ui.close_overlays()
                >
                    <Icon name=IconName::X class="af-icon--sm" />
                </button>
            </div>
        </div>

        <div class="mh-player-menu-list af-v2-scroll">
            <button
                type="button"
                class="mh-player-menu-row"
                role="menuitemradio"
                aria-checked=move || selected().is_none().to_string()
                on:click=move |_| {
                    controller.select_subtitle(None);
                    ui.announce("Subtitles off");
                    ui.close_overlays();
                }
            >
                <span class="mh-player-menu-check" aria-hidden="true">
                    <Show when=move || selected().is_none()>
                        <Icon name=IconName::Check class="af-icon--sm" />
                    </Show>
                </span>
                <span class="mh-player-menu-label">"Off"</span>
            </button>

            <For each=tracks key=|t| t.index let:track>
                {
                    let idx = track.index;
                    let label = track.display_title.clone();
                    let announce_title = track.display_title.clone();
                    let renderer = track.renderer;
                    let disabled = renderer == SubtitleRenderer::Unsupported;
                    let is_forced = track.is_forced;
                    let is_sdh = track.is_hearing_impaired;
                    let badge = subtitle_renderer_badge(renderer);
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            disabled=disabled
                            aria-checked=move || (selected() == Some(idx)).to_string()
                            on:click=move |_| {
                                controller.select_subtitle(Some(idx));
                                if renderer == SubtitleRenderer::BurnIn {
                                    ui.announce(format!(
                                        "Subtitles set to {announce_title}, restarting stream"
                                    ));
                                } else {
                                    ui.announce(format!("Subtitles set to {announce_title}"));
                                }
                                ui.close_overlays();
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || selected() == Some(idx)>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-copy">
                                <span class="mh-player-menu-label">{label}</span>
                                {(is_forced || is_sdh || badge.is_some()).then(|| {
                                    view! {
                                        <span class="mh-player-menu-tags">
                                            {is_forced.then(|| view! { <span class="mh-player-tag">"Forced"</span> })}
                                            {is_sdh.then(|| view! { <span class="mh-player-tag">"SDH"</span> })}
                                            {badge.map(|b| {
                                                let tone = (renderer == SubtitleRenderer::BurnIn)
                                                    .then_some("warn");
                                                view! { <span class="mh-player-tag" data-tone=tone>{b}</span> }
                                            })}
                                        </span>
                                    }
                                })}
                            </span>
                        </button>
                    }
                }
            </For>

            <div class="mh-player-menu-sep" role="separator"></div>

            <button
                type="button"
                class="mh-player-menu-row mh-player-menu-row--nav"
                role="menuitem"
                aria-haspopup="menu"
                on:click=move |_| {
                    ui.active_menu
                        .set(Some(PlayerMenu::Settings(SettingsView::SubtitleOffset)));
                }
            >
                <span class="mh-player-menu-label">"Timing offset"</span>
                <span class="mh-player-menu-val">
                    <span>{offset_label}</span>
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </span>
            </button>

            <Show when=has_text_tracks>
                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    aria-haspopup="menu"
                    on:click=move |_| {
                        ui.active_menu
                            .set(Some(PlayerMenu::Settings(SettingsView::SecondarySubtitle)));
                    }
                >
                    <span class="mh-player-menu-label">"Secondary subtitle"</span>
                    <span class="mh-player-menu-val">
                        <span class="mh-player-menu-val-text">
                            {move || secondary_subtitle_summary(controller)}
                        </span>
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </span>
                </button>
            </Show>
        </div>
    }
}

#[component]
fn AudioMenu(controller: PlayerController, ui: UiState) -> impl IntoView {
    let tracks = move || {
        controller.session.with(|s| {
            s.as_ref()
                .map(|x| x.audio_tracks.clone())
                .unwrap_or_default()
        })
    };
    let selected = move || controller.selected_audio.get();

    view! {
        <div class="mh-player-menu-head">
            <span class="mh-player-menu-title">"Audio"</span>
            <button
                type="button"
                class="mh-player-menu-close"
                aria-label="Close audio menu"
                on:click=move |_| ui.close_overlays()
            >
                <Icon name=IconName::X class="af-icon--sm" />
            </button>
        </div>

        <div class="mh-player-menu-list af-v2-scroll">
            <For each=tracks key=|t| t.index let:track>
                {
                    let idx = track.index;
                    let label = track.display_title.clone();
                    let announce_title = track.display_title.clone();
                    let meta = match (track.bitrate, track.is_default) {
                        (Some(br), true) if br > 0 => Some(format!("{} · Default", format_bitrate(br))),
                        (Some(br), false) if br > 0 => Some(format_bitrate(br)),
                        (_, true) => Some("Default".to_string()),
                        _ => None,
                    };
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            aria-checked=move || (selected() == Some(idx)).to_string()
                            on:click=move |_| {
                                controller.select_audio(idx);
                                ui.announce(format!("Audio set to {announce_title}"));
                                ui.close_overlays();
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || selected() == Some(idx)>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-copy">
                                <span class="mh-player-menu-label">{label}</span>
                                {meta.map(|m| view! { <span class="mh-player-menu-sub">{m}</span> })}
                            </span>
                        </button>
                    }
                }
            </For>
        </div>
    }
}

fn secondary_subtitle_summary(controller: PlayerController) -> String {
    let Some(idx) = controller.secondary_subtitle.get() else {
        return "Off".to_string();
    };
    controller
        .session
        .with(|s| {
            s.as_ref()?
                .subtitle_tracks
                .iter()
                .find(|t| t.index == idx)
                .map(|t| t.display_title.clone())
        })
        .unwrap_or_else(|| "Off".to_string())
}

fn auto_bitrate_hint(controller: PlayerController) -> Option<String> {
    if let Some(bps) = controller.estimated_auto_bitrate.get() {
        return Some(format!("{} est.", format_bitrate(bps)));
    }
    let cap = controller
        .session
        .with(|s| s.as_ref().and_then(|x| x.max_streaming_bitrate));
    if let Some(bps) = cap {
        return Some(format_bitrate(bps));
    }
    let est = controller.stats.with(|s| s.bandwidth_estimate_bps);
    est.filter(|b| b.is_finite() && *b > 0.0)
        .map(|b| format!("{} est.", format_bitrate_f64(b)))
}

#[component]
fn SettingsRoot(controller: PlayerController, ui: UiState) -> impl IntoView {
    let go = move |sub: SettingsView| ui.active_menu.set(Some(PlayerMenu::Settings(sub)));
    let is_live = move || controller.is_live.get();
    let has_versions = move || {
        controller
            .item
            .with(|item| item.as_ref().is_some_and(|i| i.versions.len() >= 2))
    };
    let has_text_subs = move || {
        controller.session.with(|s| {
            s.as_ref().is_some_and(|x| {
                x.subtitle_tracks
                    .iter()
                    .any(|t| t.renderer == SubtitleRenderer::Text)
            })
        })
    };
    let active_version_name = move || {
        let selected = controller.selected_version.get();
        controller
            .item
            .with(|item| {
                let versions = &item.as_ref()?.versions;
                selected
                    .as_deref()
                    .and_then(|id| versions.iter().find(|v| v.media_source_id == id))
                    .or_else(|| versions.first())
                    .map(|v| v.name.clone())
            })
            .unwrap_or_default()
    };
    let autoplay_enabled = move || {
        let server_default = controller.item.with(|i| {
            i.as_ref()
                .is_some_and(|x| x.prefs.enable_next_episode_auto_play)
        });
        controller
            .prefs
            .get()
            .autoplay_next
            .unwrap_or(server_default)
    };

    view! {
        <div class="mh-player-menu-head">
            <span class="mh-player-menu-title">"Settings"</span>
            <button
                type="button"
                class="mh-player-menu-close"
                aria-label="Close settings menu"
                on:click=move |_| ui.close_overlays()
            >
                <Icon name=IconName::X class="af-icon--sm" />
            </button>
        </div>

        <div class="mh-player-menu-list af-v2-scroll">
            <button
                type="button"
                class="mh-player-menu-row mh-player-menu-row--nav"
                role="menuitem"
                aria-haspopup="menu"
                on:click=move |_| go(SettingsView::Quality)
            >
                <span class="mh-player-menu-leading">
                    <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                    <span class="mh-player-menu-label">"Quality"</span>
                </span>
                <span class="mh-player-menu-val">
                    <span class="mh-player-menu-val-text">
                        {move || quality_summary(controller.quality.get())}
                    </span>
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </span>
            </button>

            <Show when=move || !is_live()>
                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    aria-haspopup="menu"
                    on:click=move |_| go(SettingsView::Speed)
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::Gauge class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Speed"</span>
                    </span>
                    <span class="mh-player-menu-val">
                        <span>{move || format_rate_label(controller.playback_rate.get())}</span>
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </span>
                </button>
            </Show>

            <button
                type="button"
                class="mh-player-menu-row mh-player-menu-row--nav"
                role="menuitem"
                aria-haspopup="menu"
                on:click=move |_| go(SettingsView::Aspect)
            >
                <span class="mh-player-menu-leading">
                    <Icon name=IconName::Maximize class="af-icon--sm" />
                    <span class="mh-player-menu-label">"Aspect ratio"</span>
                </span>
                <span class="mh-player-menu-val">
                    <span>{move || aspect_label(controller.aspect.get())}</span>
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </span>
            </button>

            <Show when=has_versions>
                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    aria-haspopup="menu"
                    on:click=move |_| go(SettingsView::Version)
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::Layers class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Version"</span>
                    </span>
                    <span class="mh-player-menu-val">
                        <span class="mh-player-menu-val-text">{active_version_name}</span>
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </span>
                </button>
            </Show>

            <Show when=move || !is_live()>
                <div class="mh-player-menu-sep" role="separator"></div>

                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    aria-haspopup="menu"
                    on:click=move |_| go(SettingsView::SubtitleStyle)
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::Captions class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Subtitle appearance"</span>
                    </span>
                    <span class="mh-player-menu-val">
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </span>
                </button>

                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    aria-haspopup="menu"
                    on:click=move |_| go(SettingsView::SubtitleOffset)
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::Clock class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Subtitle offset"</span>
                    </span>
                    <span class="mh-player-menu-val">
                        <span>{move || format_offset(controller.subtitle_offset_secs.get())}</span>
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </span>
                </button>

                <Show when=has_text_subs>
                    <button
                        type="button"
                        class="mh-player-menu-row mh-player-menu-row--nav"
                        role="menuitem"
                        aria-haspopup="menu"
                        on:click=move |_| go(SettingsView::SecondarySubtitle)
                    >
                        <span class="mh-player-menu-leading">
                            <Icon name=IconName::Captions class="af-icon--sm" />
                            <span class="mh-player-menu-label">"Secondary subtitle"</span>
                        </span>
                        <span class="mh-player-menu-val">
                            <span class="mh-player-menu-val-text">
                                {move || secondary_subtitle_summary(controller)}
                            </span>
                            <Icon name=IconName::ChevronRight class="af-icon--sm" />
                        </span>
                    </button>
                </Show>

                <div class="mh-player-menu-sep" role="separator"></div>

                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    aria-haspopup="menu"
                    on:click=move |_| go(SettingsView::Segments)
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::FastForward class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Skip segments"</span>
                    </span>
                    <span class="mh-player-menu-val">
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </span>
                </button>

                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitemcheckbox"
                    aria-checked=move || autoplay_enabled().to_string()
                    on:click=move |_| {
                        let next = !autoplay_enabled();
                        controller.update_prefs(|p| p.autoplay_next = Some(next));
                        ui.announce(if next {
                            "Autoplay next episode on"
                        } else {
                            "Autoplay next episode off"
                        });
                    }
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::SkipForward class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Autoplay next"</span>
                    </span>
                    <span
                        class=move || {
                            if autoplay_enabled() {
                                "mh-player-state-pill mh-player-state-pill--on"
                            } else {
                                "mh-player-state-pill"
                            }
                        }
                    >
                        {move || if autoplay_enabled() { "On" } else { "Off" }}
                    </span>
                </button>
            </Show>

            <div class="mh-player-menu-sep" role="separator"></div>

            <Show when=move || controller.pip_supported.get()>
                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav mh-player-menu-mobile-only"
                    role="menuitemcheckbox"
                    aria-checked=move || controller.pip.get().to_string()
                    on:click=move |_| {
                        controller.toggle_pip();
                        ui.close_overlays();
                    }
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::PictureInPicture2 class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Picture in Picture"</span>
                    </span>
                    <span
                        class=move || {
                            if controller.pip.get() {
                                "mh-player-state-pill mh-player-state-pill--on"
                            } else {
                                "mh-player-state-pill"
                            }
                        }
                    >
                        {move || if controller.pip.get() { "On" } else { "Off" }}
                    </span>
                </button>
            </Show>

            <button
                type="button"
                class="mh-player-menu-row mh-player-menu-row--nav"
                role="menuitemcheckbox"
                aria-checked=move || ui.stats_open.get().to_string()
                on:click=move |_| {
                    let next = !ui.stats_open.get_untracked();
                    ui.stats_open.set(next);
                    ui.announce(if next {
                        "Playback info shown"
                    } else {
                        "Playback info hidden"
                    });
                    ui.close_overlays();
                }
            >
                <span class="mh-player-menu-leading">
                    <Icon name=IconName::Activity class="af-icon--sm" />
                    <span class="mh-player-menu-label">"Playback info"</span>
                </span>
                <kbd class="mh-player-kbd">"I"</kbd>
            </button>

            <button
                type="button"
                class="mh-player-menu-row mh-player-menu-row--nav"
                role="menuitem"
                on:click=move |_| ui.open_shortcuts(Some("mhp-btn-settings"), controller)
            >
                <span class="mh-player-menu-leading">
                    <Icon name=IconName::Keyboard class="af-icon--sm" />
                    <span class="mh-player-menu-label">"Keyboard shortcuts"</span>
                </span>
                <kbd class="mh-player-kbd">"?"</kbd>
            </button>
        </div>
    }
}

#[component]
fn QualitySubmenu(controller: PlayerController, ui: UiState, back: Callback<()>) -> impl IntoView {
    let active = move || controller.quality.get();
    view! {
        <SubmenuHeader title="Quality" on_back=back ui=ui />
        <div class="mh-player-menu-list af-v2-scroll">
            <button
                type="button"
                class="mh-player-menu-row"
                role="menuitemradio"
                aria-checked=move || (active() == QualityPreference::Auto).to_string()
                on:click=move |_| {
                    controller.set_quality(QualityPreference::Auto);
                    ui.announce("Quality set to Auto");
                    ui.close_overlays();
                }
            >
                <span class="mh-player-menu-check" aria-hidden="true">
                    <Show when=move || active() == QualityPreference::Auto>
                        <Icon name=IconName::Check class="af-icon--sm" />
                    </Show>
                </span>
                <span class="mh-player-menu-copy">
                    <span class="mh-player-menu-label">"Auto"</span>
                    <span class="mh-player-menu-sub">
                        {move || {
                            auto_bitrate_hint(controller)
                                .unwrap_or_else(|| "Adjusts to your connection".to_string())
                        }}
                    </span>
                </span>
            </button>

            {PLAYER_QUALITY_PRESETS
                .into_iter()
                .map(|(bps, label)| {
                    let target = QualityPreference::MaxBitrate(bps);
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            aria-checked=move || (active() == target).to_string()
                            on:click=move |_| {
                                controller.set_quality(target);
                                ui.announce(format!("Quality set to {label}"));
                                ui.close_overlays();
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || active() == target>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-label">{label}</span>
                        </button>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[component]
fn SpeedSubmenu(controller: PlayerController, ui: UiState, back: Callback<()>) -> impl IntoView {
    view! {
        <SubmenuHeader title="Speed" on_back=back ui=ui />
        <div class="mh-player-menu-list af-v2-scroll">
            {PLAYER_PLAYBACK_RATES
                .into_iter()
                .map(|rate_f32| {
                    let rate = f64::from(rate_f32);
                    let label = format_rate_label(rate);
                    let announce_label = label.clone();
                    let is_active = move || (controller.playback_rate.get() - rate).abs() < 0.01;
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            aria-checked=move || is_active().to_string()
                            on:click=move |_| {
                                controller.set_playback_rate(rate);
                                ui.announce(format!("Playback speed {announce_label}"));
                                ui.close_overlays();
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=is_active>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-label">{label}</span>
                        </button>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[component]
fn AspectSubmenu(controller: PlayerController, ui: UiState, back: Callback<()>) -> impl IntoView {
    let modes = [AspectMode::Auto, AspectMode::Cover, AspectMode::Fill];
    view! {
        <SubmenuHeader title="Aspect ratio" on_back=back ui=ui />
        <div class="mh-player-menu-list af-v2-scroll">
            {modes
                .into_iter()
                .map(|mode| {
                    let label = aspect_label(mode);
                    let hint = aspect_hint(mode);
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            aria-checked=move || (controller.aspect.get() == mode).to_string()
                            on:click=move |_| {
                                controller.set_aspect(mode);
                                ui.announce(format!("Aspect ratio {label}"));
                                ui.close_overlays();
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || controller.aspect.get() == mode>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-copy">
                                <span class="mh-player-menu-label">{label}</span>
                                <span class="mh-player-menu-sub">{hint}</span>
                            </span>
                        </button>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[component]
fn SubtitleStyleSubmenu(
    controller: PlayerController,
    ui: UiState,
    back: Callback<()>,
) -> impl IntoView {
    let style = move || controller.prefs.get().subtitle_appearance;
    let is_default = move || style() == SubtitleAppearance::default();

    view! {
        <SubmenuHeader title="Subtitle appearance" on_back=back ui=ui />
        <div class="mh-player-menu-body af-v2-scroll">
            <div class="mh-player-sub-preview" aria-hidden="true">
                <span
                    class="mh-player-cue-line mh-player-cue-line--sample"
                    data-size=move || size_attr(style().size)
                    data-color=move || color_attr(style().color)
                    data-bg=move || bg_attr(style().background)
                    data-edge=move || edge_attr(style().edge)
                    data-font=move || font_attr(style().font)
                >
                    "Did you hear the foghorn?"
                </span>
            </div>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-sub-size-lbl">"Size"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-sub-size-lbl">
                    {[
                        (SubtitleSize::Small, "Small"),
                        (SubtitleSize::Normal, "Normal"),
                        (SubtitleSize::Large, "Large"),
                        (SubtitleSize::ExtraLarge, "XL"),
                    ]
                    .into_iter()
                    .map(|(val, label)| {
                        view! {
                            <button
                                type="button"
                                class=move || {
                                    if style().size == val {
                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                    } else {
                                        "mh-player-seg-btn"
                                    }
                                }
                                role="radio"
                                aria-checked=move || (style().size == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| p.subtitle_appearance.size = val);
                                    ui.announce(format!("Subtitle size {label}"));
                                }
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
                </div>
            </div>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-sub-color-lbl">"Colour"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-sub-color-lbl">
                    {[
                        (SubtitleColor::White, "White", "white"),
                        (SubtitleColor::Yellow, "Yellow", "yellow"),
                        (SubtitleColor::Cyan, "Cyan", "cyan"),
                        (SubtitleColor::Green, "Green", "green"),
                    ]
                    .into_iter()
                    .map(|(val, label, swatch)| {
                        view! {
                            <button
                                type="button"
                                class=move || {
                                    if style().color == val {
                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                    } else {
                                        "mh-player-seg-btn"
                                    }
                                }
                                role="radio"
                                aria-checked=move || (style().color == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| p.subtitle_appearance.color = val);
                                    ui.announce(format!("Subtitle colour {label}"));
                                }
                            >
                                <span class="mh-player-swatch" data-swatch=swatch aria-hidden="true"></span>
                                <span>{label}</span>
                            </button>
                        }
                    })
                    .collect_view()}
                </div>
            </div>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-sub-bg-lbl">"Background"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-sub-bg-lbl">
                    {[
                        (SubtitleBackground::None, "None"),
                        (SubtitleBackground::Translucent, "Soft"),
                        (SubtitleBackground::Opaque, "Solid"),
                    ]
                    .into_iter()
                    .map(|(val, label)| {
                        view! {
                            <button
                                type="button"
                                class=move || {
                                    if style().background == val {
                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                    } else {
                                        "mh-player-seg-btn"
                                    }
                                }
                                role="radio"
                                aria-checked=move || (style().background == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| p.subtitle_appearance.background = val);
                                    ui.announce(format!("Subtitle background {label}"));
                                }
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
                </div>
            </div>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-sub-edge-lbl">"Outline"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-sub-edge-lbl">
                    {[
                        (SubtitleEdge::None, "None"),
                        (SubtitleEdge::Outline, "Outline"),
                    ]
                    .into_iter()
                    .map(|(val, label)| {
                        view! {
                            <button
                                type="button"
                                class=move || {
                                    if style().edge == val {
                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                    } else {
                                        "mh-player-seg-btn"
                                    }
                                }
                                role="radio"
                                aria-checked=move || (style().edge == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| p.subtitle_appearance.edge = val);
                                    ui.announce(format!("Subtitle outline {label}"));
                                }
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
                </div>
            </div>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-sub-pos-lbl">"Position"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-sub-pos-lbl">
                    {[
                        (SubtitlePosition::Bottom, "Bottom"),
                        (SubtitlePosition::Raised, "Raised"),
                        (SubtitlePosition::Top, "Top"),
                    ]
                    .into_iter()
                    .map(|(val, label)| {
                        view! {
                            <button
                                type="button"
                                class=move || {
                                    if style().position == val {
                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                    } else {
                                        "mh-player-seg-btn"
                                    }
                                }
                                role="radio"
                                aria-checked=move || (style().position == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| p.subtitle_appearance.position = val);
                                    ui.announce(format!("Subtitle position {label}"));
                                }
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
                </div>
            </div>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-sub-font-lbl">"Font"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-sub-font-lbl">
                    {[
                        (SubtitleFont::Sans, "Sans"),
                        (SubtitleFont::Serif, "Serif"),
                        (SubtitleFont::Mono, "Mono"),
                    ]
                    .into_iter()
                    .map(|(val, label)| {
                        view! {
                            <button
                                type="button"
                                class=move || {
                                    if style().font == val {
                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                    } else {
                                        "mh-player-seg-btn"
                                    }
                                }
                                role="radio"
                                aria-checked=move || (style().font == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| p.subtitle_appearance.font = val);
                                    ui.announce(format!("Subtitle font {label}"));
                                }
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()}
                </div>
            </div>

            <button
                type="button"
                class="af-v2-btn af-v2-btn--sm af-v2-btn--block mh-player-menu-btn"
                disabled=is_default
                on:click=move |_| {
                    controller.update_prefs(|p| p.subtitle_appearance = SubtitleAppearance::default());
                    ui.announce("Subtitle appearance reset to defaults");
                }
            >
                "Reset to defaults"
            </button>
        </div>
    }
}

#[component]
fn SubtitleOffsetSubmenu(
    controller: PlayerController,
    ui: UiState,
    back: Callback<()>,
) -> impl IntoView {
    let offset = move || controller.subtitle_offset_secs.get();
    let adjust = move |delta: f64| {
        let next =
            ((controller.subtitle_offset_secs.get_untracked() + delta) * 10.0).round() / 10.0;
        controller.set_subtitle_offset(next);
        ui.announce(format!("Subtitle offset {}", format_offset(next)));
    };
    let status_hint = move || {
        let v = offset();
        if v.abs() < 0.05 {
            "In sync with video"
        } else if v > 0.0 {
            "Subtitles appear later"
        } else {
            "Subtitles appear earlier"
        }
    };

    view! {
        <SubmenuHeader title="Subtitle offset" on_back=back ui=ui />
        <div class="mh-player-menu-body">
            <p class="mh-player-menu-hint">
                "Nudge text and styled subtitles in 0.1-second steps if dialogue feels slightly off."
            </p>
            <div class="mh-player-offset-readout">
                <span class="mh-player-offset-val">{move || format_offset(offset())}</span>
                <span class="mh-player-offset-hint">{status_hint}</span>
            </div>
            <div class="mh-player-offset-controls">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    aria-label="0.5 seconds earlier"
                    on:click=move |_| adjust(-0.5)
                >
                    {format!("{MINUS}0.5 s")}
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    aria-label="0.1 seconds earlier"
                    on:click=move |_| adjust(-0.1)
                >
                    {format!("{MINUS}0.1 s")}
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    aria-label="0.1 seconds later"
                    on:click=move |_| adjust(0.1)
                >
                    "+0.1 s"
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    aria-label="0.5 seconds later"
                    on:click=move |_| adjust(0.5)
                >
                    "+0.5 s"
                </button>
            </div>
            <button
                type="button"
                class="af-v2-btn af-v2-btn--sm af-v2-btn--block mh-player-menu-btn"
                disabled=move || offset().abs() < 0.05
                on:click=move |_| {
                    controller.set_subtitle_offset(0.0);
                    ui.announce("Subtitle offset reset to 0 seconds");
                }
            >
                "Reset offset"
            </button>
        </div>
    }
}

#[component]
fn SecondarySubtitleSubmenu(
    controller: PlayerController,
    ui: UiState,
    back: Callback<()>,
) -> impl IntoView {
    let tracks = move || {
        let primary = controller.selected_subtitle.get();
        controller.session.with(|s| {
            s.as_ref()
                .map(|x| {
                    x.subtitle_tracks
                        .iter()
                        .filter(|t| {
                            t.renderer == SubtitleRenderer::Text && Some(t.index) != primary
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    };
    let selected = move || controller.secondary_subtitle.get();

    view! {
        <SubmenuHeader title="Secondary subtitle" on_back=back ui=ui />
        <div class="mh-player-menu-list af-v2-scroll">
            <p class="mh-player-menu-hint mh-player-menu-hint--padded">
                "Shown above the primary track. Text subtitles only."
            </p>
            <button
                type="button"
                class="mh-player-menu-row"
                role="menuitemradio"
                aria-checked=move || selected().is_none().to_string()
                on:click=move |_| {
                    controller.select_secondary_subtitle(None);
                    ui.announce("Secondary subtitle off");
                    ui.close_overlays();
                }
            >
                <span class="mh-player-menu-check" aria-hidden="true">
                    <Show when=move || selected().is_none()>
                        <Icon name=IconName::Check class="af-icon--sm" />
                    </Show>
                </span>
                <span class="mh-player-menu-label">"Off"</span>
            </button>

            <For each=tracks key=|t| t.index let:track>
                {
                    let idx = track.index;
                    let label = track.display_title.clone();
                    let announce_title = track.display_title.clone();
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            aria-checked=move || (selected() == Some(idx)).to_string()
                            on:click=move |_| {
                                controller.select_secondary_subtitle(Some(idx));
                                ui.announce(format!("Secondary subtitle set to {announce_title}"));
                                ui.close_overlays();
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || selected() == Some(idx)>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-label">{label}</span>
                        </button>
                    }
                }
            </For>

            <Show when=move || tracks().is_empty()>
                <p class="mh-player-menu-hint mh-player-menu-hint--padded">
                    "No other text subtitle tracks are available for this video."
                </p>
            </Show>
        </div>
    }
}

#[component]
fn VersionSubmenu(controller: PlayerController, ui: UiState, back: Callback<()>) -> impl IntoView {
    let versions = move || {
        controller.item.with(|item| {
            item.as_ref()
                .map(|i| i.versions.clone())
                .unwrap_or_default()
        })
    };
    let selected = move || controller.selected_version.get();

    view! {
        <SubmenuHeader title="Version" on_back=back ui=ui />
        <div class="mh-player-menu-list af-v2-scroll">
            <For each=versions key=|v| v.media_source_id.clone() let:version>
                {
                    let id = version.media_source_id.clone();
                    let id_check = id.clone();
                    let name = version.name.clone();
                    let announce_name = name.clone();
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            aria-checked=move || (selected().as_deref() == Some(id_check.as_str())).to_string()
                            on:click=move |_| {
                                controller.select_version(&id);
                                ui.announce(format!("Switched version to {announce_name}"));
                                ui.close_overlays();
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || selected().as_deref() == Some(version.media_source_id.as_str())>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-label">{name}</span>
                        </button>
                    }
                }
            </For>
        </div>
    }
}

#[component]
fn SegmentsSubmenu(controller: PlayerController, ui: UiState, back: Callback<()>) -> impl IntoView {
    let kinds = [
        MediaSegmentKind::Intro,
        MediaSegmentKind::Recap,
        MediaSegmentKind::Outro,
        MediaSegmentKind::Preview,
        MediaSegmentKind::Commercial,
    ];
    let actions = [
        SegmentAction::Ask,
        SegmentAction::Skip,
        SegmentAction::Ignore,
    ];

    view! {
        <SubmenuHeader title="Skip segments" on_back=back ui=ui />
        <div class="mh-player-menu-body af-v2-scroll">
            <p class="mh-player-menu-hint">
                "Choose whether to show a skip button, jump past automatically, or do nothing."
            </p>
            {kinds
                .into_iter()
                .map(|kind| {
                    let kind_name = segment_kind_label(kind);
                    let current = move || controller.prefs.get().segment_actions.for_kind(kind);
                    let label_id = format!("mhp-seg-lbl-{kind_name}");
                    view! {
                        <div class="mh-player-seg-row">
                            <span class="mh-player-seg-row-label" id=label_id.clone()>{kind_name}</span>
                            <div class="mh-player-seg mh-player-seg--compact" role="radiogroup" aria-labelledby=label_id>
                                {actions
                                    .into_iter()
                                    .map(|act| {
                                        let act_label = segment_action_label(act);
                                        view! {
                                            <button
                                                type="button"
                                                class=move || {
                                                    if current() == act {
                                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                                    } else {
                                                        "mh-player-seg-btn"
                                                    }
                                                }
                                                role="radio"
                                                aria-checked=move || (current() == act).to_string()
                                                on:click=move |_| {
                                                    controller.update_prefs(|p| match kind {
                                                        MediaSegmentKind::Intro => p.segment_actions.intro = act,
                                                        MediaSegmentKind::Outro => p.segment_actions.outro = act,
                                                        MediaSegmentKind::Recap => p.segment_actions.recap = act,
                                                        MediaSegmentKind::Preview => p.segment_actions.preview = act,
                                                        MediaSegmentKind::Commercial => p.segment_actions.commercial = act,
                                                        MediaSegmentKind::Unknown => {}
                                                    });
                                                    ui.announce(format!("{kind_name}: {act_label}"));
                                                }
                                            >
                                                {act_label}
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[component]
pub fn PlayerMenuHost(controller: PlayerController, ui: UiState) -> impl IntoView {
    let menu_ref = NodeRef::<leptos::html::Div>::new();

    Effect::new(move |_| {
        let Some(menu) = ui.active_menu.get() else {
            return;
        };
        let prefer = match menu {
            PlayerMenu::Subtitles
            | PlayerMenu::Audio
            | PlayerMenu::Settings(
                SettingsView::Quality
                | SettingsView::Speed
                | SettingsView::Aspect
                | SettingsView::SecondarySubtitle
                | SettingsView::Version,
            ) => Some("[role='menuitemradio'][aria-checked='true'], [role='menuitemradio']"),
            PlayerMenu::Settings(SettingsView::Root) => Some("[role='menuitem']"),
            _ => None,
        };
        Timeout::new(0, move || {
            if let Some(el) = menu_ref.get_untracked() {
                focus_initial_in(el.as_ref(), prefer);
            }
        })
        .forget();
    });

    let back_to_root = Callback::new(move |()| {
        ui.active_menu
            .set(Some(PlayerMenu::Settings(SettingsView::Root)));
    });

    let on_key_down = move |ev: KeyboardEvent| {
        let Some(el) = menu_ref.get_untracked() else {
            return;
        };
        trap_tab_focus(el.as_ref(), &ev);
        handle_menu_arrow_keys(el.as_ref(), &ev);
        if matches!(ev.key().as_str(), "ArrowLeft" | "Backspace")
            && matches!(
                ui.active_menu.get_untracked(),
                Some(PlayerMenu::Settings(view)) if view != SettingsView::Root
            )
        {
            ev.prevent_default();
            back_to_root.run(());
        }
    };

    view! {
        {move || {
            let menu = ui.active_menu.get()?;
            let is_wide = matches!(
                menu,
                PlayerMenu::Settings(SettingsView::SubtitleStyle | SettingsView::Segments)
            );
            Some(view! {
                <div class="mh-player-menu-layer">
                    <div
                        class="mh-player-scrim mh-player-scrim--mobile"
                        aria-hidden="true"
                        on:click=move |_| ui.close_overlays()
                    ></div>
                    <div
                        id="mhp-active-menu"
                        node_ref=menu_ref
                        class=if is_wide {
                            "mh-player-menu mh-player-menu--wide"
                        } else {
                            "mh-player-menu"
                        }
                        role="menu"
                        aria-label=menu_aria_label(menu)
                        data-has-panel=move || ui.active_panel.get().is_some().to_string()
                        on:keydown=on_key_down
                    >
                        <span class="mh-player-sheet-grip" aria-hidden="true"></span>
                        {match menu {
                            PlayerMenu::Subtitles => view! { <SubtitlesMenu controller=controller ui=ui /> }.into_any(),
                            PlayerMenu::Audio => view! { <AudioMenu controller=controller ui=ui /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::Root) => view! { <SettingsRoot controller=controller ui=ui /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::Quality) => view! { <QualitySubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::Speed) => view! { <SpeedSubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::Aspect) => view! { <AspectSubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::SubtitleStyle) => view! { <SubtitleStyleSubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::SubtitleOffset) => view! { <SubtitleOffsetSubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::SecondarySubtitle) => view! { <SecondarySubtitleSubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::Version) => view! { <VersionSubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                            PlayerMenu::Settings(SettingsView::Segments) => view! { <SegmentsSubmenu controller=controller ui=ui back=back_to_root /> }.into_any(),
                        }}
                    </div>
                </div>
            })
        }}
    }
}
