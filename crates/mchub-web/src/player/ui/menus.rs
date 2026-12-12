//! Anchored dialog menus for subtitles, audio tracks, and nested playback settings.

use std::cell::Cell;

use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{MediaKind, MediaSegmentKind, SubtitleRenderer, PLAYER_PLAYBACK_RATES};
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, KeyboardEvent, MouseEvent, PointerEvent};

use crate::icons::{Icon, IconName};
use crate::player::{
    clamp_subtitle_offset, AspectMode, PlayerController, QualityPreference, SegmentAction,
    SubtitleAppearance, SubtitleBackground, SubtitleColor, SubtitleEdge, SubtitleFont,
    SubtitlePosition, SubtitleSize,
};

use super::format::{
    aspect_hint, aspect_label, clean_subtitle_label, compute_anchored_menu_right,
    contains_whole_word_ci, format_bitrate, format_bitrate_f64, format_offset, format_rate_label,
    quality_options, quality_summary, segment_action_label, segment_kind_label,
    subtitle_renderer_badge, MINUS,
};
use super::state::{
    focus_initial_in, handle_menu_arrow_keys, handle_radiogroup_arrow_keys,
    is_portrait_bottom_sheet, trap_tab_focus, PlayerMenu, SettingsView, SubtitlesView, UiState,
};
use super::subtitles::{bg_attr, color_attr, edge_attr, effective_edge, font_attr, size_attr};

const SHEET_DISMISS_DRAG_PX: f64 = 64.0;

/// The `data-submenu` key of the row or link that opens `menu`, for returning focus to it.
fn submenu_key(menu: PlayerMenu) -> Option<&'static str> {
    Some(match menu {
        PlayerMenu::Settings(SettingsView::Quality) => "quality",
        PlayerMenu::Settings(SettingsView::Speed) => "speed",
        PlayerMenu::Settings(SettingsView::Aspect) => "aspect",
        PlayerMenu::Settings(SettingsView::Version) => "version",
        PlayerMenu::Settings(SettingsView::SkipLengths) => "skip-lengths",
        PlayerMenu::Settings(SettingsView::Segments) => "segments",
        PlayerMenu::Subtitles(SubtitlesView::Style) => "style",
        PlayerMenu::Subtitles(SubtitlesView::Offset) => "offset",
        PlayerMenu::Subtitles(SubtitlesView::Secondary) => "secondary",
        _ => return None,
    })
}

fn menu_aria_label(menu: PlayerMenu) -> &'static str {
    match menu {
        PlayerMenu::Subtitles(SubtitlesView::Root) => "Subtitles",
        PlayerMenu::Subtitles(SubtitlesView::Style) => "Subtitle appearance",
        PlayerMenu::Subtitles(SubtitlesView::Offset) => "Subtitle timing offset",
        PlayerMenu::Subtitles(SubtitlesView::Secondary) => "Secondary subtitle",
        PlayerMenu::Audio => "Audio track",
        PlayerMenu::Settings(SettingsView::Root) => "Playback settings",
        PlayerMenu::Settings(SettingsView::Quality) => "Quality settings",
        PlayerMenu::Settings(SettingsView::Speed) => "Playback speed",
        PlayerMenu::Settings(SettingsView::Aspect) => "Aspect ratio",
        PlayerMenu::Settings(SettingsView::Version) => "Video version",
        PlayerMenu::Settings(SettingsView::SkipLengths) => "Skip lengths",
        PlayerMenu::Settings(SettingsView::Segments) => "Skip segment behavior",
    }
}

fn selected_subtitle_is_burn_in_only(controller: PlayerController) -> bool {
    if controller.secondary_subtitle.get().is_some() {
        return false;
    }
    let Some(sel) = controller.selected_subtitle.get() else {
        return false;
    };
    controller.session.with(|s| {
        s.as_ref().is_some_and(|x| {
            x.subtitle_tracks
                .iter()
                .find(|t| t.index == sel)
                .is_some_and(|t| t.renderer == SubtitleRenderer::BurnIn)
        })
    })
}

/// A reset button disables itself once it has done its job, which would drop keyboard focus out
/// of the open menu; hand it to the submenu's back button first.
fn focus_submenu_back() {
    if let Some(back) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| {
            d.query_selector("#mhp-active-menu .mh-player-menu-back")
                .ok()
                .flatten()
        })
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
    {
        let _ = back.focus();
    }
}

#[component]
fn SubmenuHeader(
    title: &'static str,
    back_label: &'static str,
    on_back: Callback<()>,
    controller: PlayerController,
    ui: UiState,
) -> impl IntoView {
    view! {
        <div class="mh-player-menu-head mh-player-menu-head--sub">
            <button
                type="button"
                class="mh-player-menu-back"
                aria-label=back_label
                on:click=move |_| on_back.run(())
            >
                <Icon name=IconName::ChevronLeft class="af-icon--sm" />
                <span>{title}</span>
            </button>
            <button
                type="button"
                class="mh-player-menu-close"
                aria-label="Close menu"
                on:click=move |ev: MouseEvent| ui.close_menu_for(ev.detail() == 0, Some(controller))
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
    let has_active_subtitle = move || {
        controller.selected_subtitle.get().is_some()
            || controller.secondary_subtitle.get().is_some()
    };
    let burn_in_only = move || selected_subtitle_is_burn_in_only(controller);
    let offset_label = move || format_offset(controller.subtitle_offset_secs.get());

    view! {
        <div class="mh-player-menu-head">
            <span class="mh-player-menu-title">"Subtitles"</span>
            <div class="mh-player-menu-head-actions">
                <button
                    type="button"
                    class="mh-player-menu-link"
                    data-submenu="style"
                    on:click=move |_| {
                        ui.active_menu
                            .set(Some(PlayerMenu::Subtitles(SubtitlesView::Style)));
                    }
                >
                    "Style"
                </button>
                <button
                    type="button"
                    class="mh-player-menu-close"
                    aria-label="Close subtitles menu"
                    on:click=move |ev: MouseEvent| ui.close_menu_for(ev.detail() == 0, Some(controller))
                >
                    <Icon name=IconName::X class="af-icon--sm" />
                </button>
            </div>
        </div>

        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Subtitle tracks">
            <button
                type="button"
                class="mh-player-menu-row"
                role="menuitemradio"
                aria-checked=move || selected().is_none().to_string()
                on:click=move |ev: MouseEvent| {
                    controller.select_subtitle(None);
                    ui.announce("Subtitles off");
                    ui.close_menu_for(ev.detail() == 0, Some(controller));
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
                    let renderer = track.renderer;
                    let badge = subtitle_renderer_badge(renderer);
                    let label = clean_subtitle_label(&track.display_title, badge);
                    let announce_title = label.clone();
                    let disabled = renderer == SubtitleRenderer::Unsupported;
                    let is_forced = track.is_forced;
                    let is_sdh = track.is_hearing_impaired;
                    let show_forced = is_forced && !contains_whole_word_ci(&label, "forced");
                    let show_sdh = is_sdh && !contains_whole_word_ci(&label, "sdh");
                    let show_badge = badge.filter(|b| {
                        renderer == SubtitleRenderer::BurnIn || !contains_whole_word_ci(&label, b)
                    });
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            disabled=disabled
                            aria-checked=move || (selected() == Some(idx)).to_string()
                            on:click=move |ev: MouseEvent| {
                                controller.select_subtitle(Some(idx));
                                if renderer == SubtitleRenderer::BurnIn {
                                    ui.announce(format!(
                                        "Subtitles set to {announce_title}, restarting stream"
                                    ));
                                } else {
                                    ui.announce(format!("Subtitles set to {announce_title}"));
                                }
                                ui.close_menu_for(ev.detail() == 0, Some(controller));
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || selected() == Some(idx)>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-copy">
                                <span class="mh-player-menu-label">{label}</span>
                                {(show_forced || show_sdh || show_badge.is_some()).then(|| {
                                    view! {
                                        <span class="mh-player-menu-tags">
                                            {show_forced.then(|| view! { <span class="mh-player-tag">"Forced"</span> })}
                                            {show_sdh.then(|| view! { <span class="mh-player-tag">"SDH"</span> })}
                                            {show_badge.map(|b| {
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

            <Show when=move || has_active_subtitle() || has_text_tracks()>
                <div class="mh-player-menu-sep" role="separator"></div>
            </Show>

            <Show when=has_active_subtitle>
                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    disabled=burn_in_only
                    data-opens-submenu=move || (!burn_in_only()).then_some("true")
                    data-submenu="offset"
                    on:click=move |_| {
                        if burn_in_only() {
                            return;
                        }
                        ui.active_menu
                            .set(Some(PlayerMenu::Subtitles(SubtitlesView::Offset)));
                    }
                >
                    <span class="mh-player-menu-copy">
                        <span class="mh-player-menu-label">"Subtitle offset"</span>
                        {move || {
                            burn_in_only().then(|| {
                                view! {
                                    <span class="mh-player-menu-sub">
                                        "Not available for burned-in tracks"
                                    </span>
                                }
                            })
                        }}
                    </span>
                    <Show when=move || !burn_in_only()>
                        <span class="mh-player-menu-val">
                            <span>{offset_label}</span>
                            <Icon name=IconName::ChevronRight class="af-icon--sm" />
                        </span>
                    </Show>
                </button>
            </Show>

            <Show when=has_text_tracks>
                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    data-opens-submenu="true"
                    data-submenu="secondary"
                    on:click=move |_| {
                        ui.active_menu
                            .set(Some(PlayerMenu::Subtitles(SubtitlesView::Secondary)));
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
                on:click=move |ev: MouseEvent| ui.close_menu_for(ev.detail() == 0, Some(controller))
            >
                <Icon name=IconName::X class="af-icon--sm" />
            </button>
        </div>

        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Audio tracks">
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
                            on:click=move |ev: MouseEvent| {
                                controller.select_audio(idx);
                                ui.announce(format!("Audio set to {announce_title}"));
                                ui.close_menu_for(ev.detail() == 0, Some(controller));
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
    let has_autoplay_next = move || {
        !is_live()
            && controller.item.with(|item| {
                item.as_ref()
                    .is_some_and(|i| i.item.kind == MediaKind::Episode && i.next.is_some())
            })
    };
    let skip_lengths_summary = move || {
        let p = controller.prefs.get();
        format!("{}{}s / +{}s", MINUS, p.skip_back_secs, p.skip_forward_secs)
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
                on:click=move |ev: MouseEvent| ui.close_menu_for(ev.detail() == 0, Some(controller))
            >
                <Icon name=IconName::X class="af-icon--sm" />
            </button>
        </div>

        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Playback settings">
            <button
                type="button"
                class="mh-player-menu-row mh-player-menu-row--nav"
                role="menuitem"
                data-opens-submenu="true"
                data-submenu="quality"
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
                    data-opens-submenu="true"
                    data-submenu="speed"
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
                data-opens-submenu="true"
                data-submenu="aspect"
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
                    data-opens-submenu="true"
                    data-submenu="version"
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
                    data-opens-submenu="true"
                    data-submenu="skip-lengths"
                    on:click=move |_| go(SettingsView::SkipLengths)
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::RotateCw class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Skip lengths"</span>
                    </span>
                    <span class="mh-player-menu-val">
                        <span>{skip_lengths_summary}</span>
                        <Icon name=IconName::ChevronRight class="af-icon--sm" />
                    </span>
                </button>

                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    data-opens-submenu="true"
                    data-submenu="segments"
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

                <Show when=has_autoplay_next>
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

                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitemcheckbox"
                    aria-checked=move || ui.repeat_one.get().to_string()
                    on:click=move |_| {
                        let next = !ui.repeat_one.get_untracked();
                        ui.repeat_one.set(next);
                        ui.announce(if next {
                            "Repeat this video on"
                        } else {
                            "Repeat off"
                        });
                    }
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::Repeat class="af-icon--sm" />
                        <span class="mh-player-menu-label">"Repeat"</span>
                    </span>
                    <span
                        class=move || {
                            if ui.repeat_one.get() {
                                "mh-player-state-pill mh-player-state-pill--on"
                            } else {
                                "mh-player-state-pill"
                            }
                        }
                    >
                        {move || if ui.repeat_one.get() { "This video" } else { "Off" }}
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
                    on:click=move |ev: MouseEvent| {
                        controller.toggle_pip();
                        ui.close_menu_for(ev.detail() == 0, Some(controller));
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

            <Show when=move || controller.airplay_available.get()>
                <button
                    type="button"
                    class="mh-player-menu-row mh-player-menu-row--nav"
                    role="menuitem"
                    on:click=move |ev: MouseEvent| {
                        controller.show_airplay_picker();
                        ui.close_menu_for(ev.detail() == 0, Some(controller));
                    }
                >
                    <span class="mh-player-menu-leading">
                        <Icon name=IconName::Airplay class="af-icon--sm" />
                        <span class="mh-player-menu-label">"AirPlay"</span>
                    </span>
                </button>
            </Show>

            <button
                type="button"
                class="mh-player-menu-row mh-player-menu-row--nav"
                role="menuitemcheckbox"
                aria-checked=move || ui.stats_open.get().to_string()
                on:click=move |ev: MouseEvent| {
                    let next = !ui.stats_open.get_untracked();
                    ui.stats_open.set(next);
                    ui.announce(if next {
                        "Playback info opened"
                    } else {
                        "Playback info closed"
                    });
                    ui.close_menu_for(ev.detail() == 0, Some(controller));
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
                class="mh-player-menu-row mh-player-menu-row--nav mh-player-desktop-only"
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
    let options = Memo::new(move |_| {
        let session = controller.session.get();
        let stats = controller.stats.get();
        let source_dims = session
            .as_ref()
            .and_then(|s| s.video.as_ref().and_then(|v| v.width.zip(v.height)))
            .or(stats.video_resolution)
            .or_else(|| controller.video_size.get());
        let source_bitrate = session
            .as_ref()
            .and_then(|s| {
                s.bitrate
                    .or_else(|| s.video.as_ref().and_then(|v| v.bitrate))
            })
            .or_else(|| {
                stats
                    .server
                    .as_ref()
                    .and_then(|sv| sv.transcoding.as_ref().and_then(|t| t.bitrate))
            });
        quality_options(source_dims, source_bitrate, active())
    });

    view! {
        <SubmenuHeader title="Quality" back_label="Back to settings" on_back=back controller=controller ui=ui />
        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Quality options">
            <button
                type="button"
                class="mh-player-menu-row"
                role="menuitemradio"
                aria-checked=move || (active() == QualityPreference::Auto).to_string()
                on:click=move |ev: MouseEvent| {
                    controller.set_quality(QualityPreference::Auto);
                    ui.announce("Quality set to Auto");
                    ui.close_menu_for(ev.detail() == 0, Some(controller));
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

            <For each=move || options.get() key=|o| (o.bps, o.is_original) let:opt>
                {
                    let target = QualityPreference::MaxBitrate(opt.bps);
                    let label = opt.label.clone();
                    let announce_label = opt.label.clone();
                    let is_original = opt.is_original;
                    view! {
                        <button
                            type="button"
                            class="mh-player-menu-row"
                            role="menuitemradio"
                            aria-checked=move || (active() == target).to_string()
                            on:click=move |ev: MouseEvent| {
                                controller.set_quality(target);
                                ui.announce(format!("Quality set to {announce_label}"));
                                ui.close_menu_for(ev.detail() == 0, Some(controller));
                            }
                        >
                            <span class="mh-player-menu-check" aria-hidden="true">
                                <Show when=move || active() == target>
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                </Show>
                            </span>
                            <span class="mh-player-menu-label">{label}</span>
                            {is_original.then(|| view! {
                                <span class="mh-player-tag mh-player-tag--end" data-tone="accent">"Original"</span>
                            })}
                        </button>
                    }
                }
            </For>
        </div>
    }
}

#[component]
fn SpeedSubmenu(controller: PlayerController, ui: UiState, back: Callback<()>) -> impl IntoView {
    view! {
        <SubmenuHeader title="Speed" back_label="Back to settings" on_back=back controller=controller ui=ui />
        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Playback speed">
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
                            on:click=move |ev: MouseEvent| {
                                controller.set_playback_rate(rate);
                                ui.announce(format!("Playback speed {announce_label}"));
                                ui.close_menu_for(ev.detail() == 0, Some(controller));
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
        <SubmenuHeader title="Aspect ratio" back_label="Back to settings" on_back=back controller=controller ui=ui />
        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Aspect ratio">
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
                            on:click=move |ev: MouseEvent| {
                                controller.set_aspect(mode);
                                ui.announce(format!("Aspect ratio {label}"));
                                ui.close_menu_for(ev.detail() == 0, Some(controller));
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
    let bg_is_none = move || style().background == SubtitleBackground::None;
    let cur_edge = move || effective_edge(style());

    view! {
        <SubmenuHeader title="Subtitle appearance" back_label="Back to subtitles" on_back=back controller=controller ui=ui />
        <div class="mh-player-menu-body af-v2-scroll">
            <div class="mh-player-sub-preview" aria-hidden="true">
                <span
                    class="mh-player-cue-line mh-player-cue-line--sample"
                    data-size=move || size_attr(style().size)
                    data-color=move || color_attr(style().color)
                    data-bg=move || bg_attr(style().background)
                    data-edge=move || edge_attr(cur_edge())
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
                                tabindex=move || if style().size == val { "0" } else { "-1" }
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
                <span class="mh-player-opt-label" id="mhp-sub-color-lbl">"Color"</span>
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
                                tabindex=move || if style().color == val { "0" } else { "-1" }
                                aria-checked=move || (style().color == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| p.subtitle_appearance.color = val);
                                    ui.announce(format!("Subtitle color {label}"));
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
                                tabindex=move || if style().background == val { "0" } else { "-1" }
                                aria-checked=move || (style().background == val).to_string()
                                on:click=move |_| {
                                    controller.update_prefs(|p| {
                                        p.subtitle_appearance.background = val;
                                        if val == SubtitleBackground::None {
                                            p.subtitle_appearance.edge = SubtitleEdge::Outline;
                                        }
                                    });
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
                        let is_disabled = move || val == SubtitleEdge::None && bg_is_none();
                        view! {
                            <button
                                type="button"
                                class=move || {
                                    if cur_edge() == val {
                                        "mh-player-seg-btn mh-player-seg-btn--active"
                                    } else {
                                        "mh-player-seg-btn"
                                    }
                                }
                                role="radio"
                                tabindex=move || if cur_edge() == val { "0" } else { "-1" }
                                disabled=is_disabled
                                title=move || {
                                    is_disabled().then_some(
                                        "Outline stays on when background is off for legibility",
                                    )
                                }
                                aria-checked=move || (cur_edge() == val).to_string()
                                on:click=move |_| {
                                    if is_disabled() {
                                        return;
                                    }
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
                                tabindex=move || if style().position == val { "0" } else { "-1" }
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
                                tabindex=move || if style().font == val { "0" } else { "-1" }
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
                    focus_submenu_back();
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
    let burn_in_only = move || selected_subtitle_is_burn_in_only(controller);
    let adjust = move |delta: f64| {
        if burn_in_only() {
            return;
        }
        let next = clamp_subtitle_offset(controller.subtitle_offset_secs.get_untracked() + delta);
        controller.set_subtitle_offset(next);
        ui.announce(format!("Subtitle offset {}", format_offset(next)));
    };
    let status_hint = move || {
        if burn_in_only() {
            return "Unavailable for burned-in tracks";
        }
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
        <SubmenuHeader title="Subtitle offset" back_label="Back to subtitles" on_back=back controller=controller ui=ui />
        <div class="mh-player-menu-body af-v2-scroll">
            <p class="mh-player-menu-hint">
                {move || {
                    if burn_in_only() {
                        "Burned-in subtitles are encoded into the video and can't be shifted."
                    } else {
                        "Nudge text, styled, and bitmap subtitles earlier or later. Burned-in tracks can't be shifted."
                    }
                }}
            </p>
            <div class="mh-player-offset-readout">
                <span class="mh-player-offset-val">{move || format_offset(offset())}</span>
                <span class="mh-player-offset-hint">{status_hint}</span>
            </div>
            <div class="mh-player-offset-controls">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="5 seconds earlier"
                    on:click=move |_| adjust(-5.0)
                >
                    {format!("{MINUS}5 s")}
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="1 second earlier"
                    on:click=move |_| adjust(-1.0)
                >
                    {format!("{MINUS}1 s")}
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="1 second later"
                    on:click=move |_| adjust(1.0)
                >
                    "+1 s"
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="5 seconds later"
                    on:click=move |_| adjust(5.0)
                >
                    "+5 s"
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="0.5 seconds earlier"
                    on:click=move |_| adjust(-0.5)
                >
                    {format!("{MINUS}0.5 s")}
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="0.1 seconds earlier"
                    on:click=move |_| adjust(-0.1)
                >
                    {format!("{MINUS}0.1 s")}
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="0.1 seconds later"
                    on:click=move |_| adjust(0.1)
                >
                    "+0.1 s"
                </button>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm mh-player-menu-btn"
                    disabled=burn_in_only
                    aria-label="0.5 seconds later"
                    on:click=move |_| adjust(0.5)
                >
                    "+0.5 s"
                </button>
            </div>
            <button
                type="button"
                class="af-v2-btn af-v2-btn--sm af-v2-btn--block mh-player-menu-btn"
                disabled=move || burn_in_only() || offset().abs() < 0.05
                on:click=move |_| {
                    if burn_in_only() {
                        return;
                    }
                    controller.set_subtitle_offset(0.0);
                    ui.announce("Subtitle offset reset to 0 seconds");
                    focus_submenu_back();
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
        <SubmenuHeader title="Secondary subtitle" back_label="Back to subtitles" on_back=back controller=controller ui=ui />
        <p class="mh-player-menu-hint mh-player-menu-hint--padded">
            "Shown above the primary track. Text subtitles only."
        </p>
        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Secondary subtitle tracks">
            <button
                type="button"
                class="mh-player-menu-row"
                role="menuitemradio"
                aria-checked=move || selected().is_none().to_string()
                on:click=move |ev: MouseEvent| {
                    controller.select_secondary_subtitle(None);
                    ui.announce("Secondary subtitle off");
                    ui.close_menu_for(ev.detail() == 0, Some(controller));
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
                            on:click=move |ev: MouseEvent| {
                                controller.select_secondary_subtitle(Some(idx));
                                ui.announce(format!("Secondary subtitle set to {announce_title}"));
                                ui.close_menu_for(ev.detail() == 0, Some(controller));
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
        </div>
        <Show when=move || tracks().is_empty()>
            <p class="mh-player-menu-hint mh-player-menu-hint--padded">
                "No other text subtitle tracks are available for this video."
            </p>
        </Show>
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
        <SubmenuHeader title="Version" back_label="Back to settings" on_back=back controller=controller ui=ui />
        <div class="mh-player-menu-list af-v2-scroll" role="menu" aria-label="Video versions">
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
                            on:click=move |ev: MouseEvent| {
                                controller.select_version(&id);
                                ui.announce(format!("Switched version to {announce_name}"));
                                ui.close_menu_for(ev.detail() == 0, Some(controller));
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
fn SkipLengthsSubmenu(
    controller: PlayerController,
    ui: UiState,
    back: Callback<()>,
) -> impl IntoView {
    let back_choices: [u32; 4] = [5, 10, 15, 30];
    let forward_choices: [u32; 4] = [10, 15, 30, 60];
    let skip_back = move || controller.prefs.get().skip_back_secs;
    let skip_forward = move || controller.prefs.get().skip_forward_secs;
    let is_default = move || skip_back() == 10 && skip_forward() == 30;

    view! {
        <SubmenuHeader title="Skip lengths" back_label="Back to settings" on_back=back controller=controller ui=ui />
        <div class="mh-player-menu-body af-v2-scroll">
            <p class="mh-player-menu-hint">
                "Choose how far the skip buttons and keyboard steps jump."
            </p>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-skip-back-lbl">"Back"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-skip-back-lbl">
                    {back_choices
                        .into_iter()
                        .map(|secs| {
                            view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if skip_back() == secs {
                                            "mh-player-seg-btn mh-player-seg-btn--active"
                                        } else {
                                            "mh-player-seg-btn"
                                        }
                                    }
                                    role="radio"
                                    tabindex=move || if skip_back() == secs { "0" } else { "-1" }
                                    aria-checked=move || (skip_back() == secs).to_string()
                                    on:click=move |_| {
                                        controller.update_prefs(|p| p.skip_back_secs = secs);
                                        ui.announce(format!("Skip back {secs} seconds"));
                                    }
                                >
                                    {format!("{secs} s")}
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>

            <div class="mh-player-opt-group">
                <span class="mh-player-opt-label" id="mhp-skip-fwd-lbl">"Forward"</span>
                <div class="mh-player-seg" role="radiogroup" aria-labelledby="mhp-skip-fwd-lbl">
                    {forward_choices
                        .into_iter()
                        .map(|secs| {
                            view! {
                                <button
                                    type="button"
                                    class=move || {
                                        if skip_forward() == secs {
                                            "mh-player-seg-btn mh-player-seg-btn--active"
                                        } else {
                                            "mh-player-seg-btn"
                                        }
                                    }
                                    role="radio"
                                    tabindex=move || if skip_forward() == secs { "0" } else { "-1" }
                                    aria-checked=move || (skip_forward() == secs).to_string()
                                    on:click=move |_| {
                                        controller.update_prefs(|p| p.skip_forward_secs = secs);
                                        ui.announce(format!("Skip forward {secs} seconds"));
                                    }
                                >
                                    {format!("{secs} s")}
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
                    controller.update_prefs(|p| {
                        p.skip_back_secs = 10;
                        p.skip_forward_secs = 30;
                    });
                    ui.announce("Skip lengths reset to defaults");
                    focus_submenu_back();
                }
            >
                "Reset to defaults"
            </button>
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
        <SubmenuHeader title="Skip segments" back_label="Back to settings" on_back=back controller=controller ui=ui />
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
                                                tabindex=move || if current() == act { "0" } else { "-1" }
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
    let focus_timer = StoredValue::new_local(Option::<Timeout>::None);
    let drag_state = StoredValue::new_local(Cell::new(Option::<(i32, f64)>::None));
    let drag_offset_y = RwSignal::new(0.0_f64);
    let anchor_tick = RwSignal::new(0u64);

    let anchor_resize = window_event_listener(leptos::ev::resize, move |_| {
        let _ = anchor_tick.try_update(|n| *n = n.wrapping_add(1));
    });

    on_cleanup(move || {
        anchor_resize.remove();
        let _ = focus_timer.try_update_value(|slot| slot.take());
    });

    // Anchor CC and Audio popovers directly above their trigger buttons on wide viewports,
    // clamped inside stage insets and clear of any docked side panel.
    let menu_anchor_right = move || -> String {
        let _ = anchor_tick.get();
        if ui.compact_viewport.get() {
            return String::new();
        }
        let Some(menu) = ui.active_menu.get() else {
            return String::new();
        };
        let trigger_id = match menu {
            PlayerMenu::Subtitles(_) => "mhp-btn-cc",
            PlayerMenu::Audio => "mhp-btn-audio",
            PlayerMenu::Settings(_) => return String::new(),
        };
        let has_panel = ui.active_panel.get().is_some();
        let Some(root_el) = ui.root_ref.get_untracked() else {
            return String::new();
        };
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return String::new();
        };
        let Some(btn_el) = doc.get_element_by_id(trigger_id) else {
            return String::new();
        };
        let root_rect = root_el.get_bounding_client_rect();
        let btn_rect = btn_el.get_bounding_client_rect();
        if root_rect.width() <= 0.0 || btn_rect.width() <= 0.0 {
            return String::new();
        }
        let panel_w = if has_panel {
            doc.get_element_by_id("mhp-side-panel")
                .map(|el| el.get_bounding_client_rect().width())
                .filter(|w| w.is_finite() && *w > 0.0)
                .unwrap_or(380.0)
        } else {
            0.0
        };
        let is_wide_menu = matches!(
            menu,
            PlayerMenu::Subtitles(SubtitlesView::Style)
                | PlayerMenu::Settings(SettingsView::Segments)
        );
        let target_w: f64 = if is_wide_menu { 360.0 } else { 336.0 };
        let menu_w = target_w.min((root_rect.width() - 32.0).max(0.0));
        let btn_center_from_right = root_rect.right() - (btn_rect.left() + btn_rect.width() * 0.5);
        let right_px = compute_anchored_menu_right(
            root_rect.width(),
            btn_center_from_right,
            menu_w,
            panel_w,
            16.0,
        );
        format!("{right_px:.1}px")
    };

    Effect::new(move |prev_menu: Option<Option<PlayerMenu>>| {
        drag_state.with_value(|c| c.set(None));
        drag_offset_y.set(0.0);
        let current = ui.active_menu.get();
        let Some(menu) = current else {
            let _ = focus_timer.try_update_value(|slot| slot.take());
            return current;
        };
        // Stepping back from a submenu lands on the row that opened it.
        let returning_from = prev_menu.flatten().and_then(|prev| {
            let parent = match prev {
                PlayerMenu::Subtitles(v) if v != SubtitlesView::Root => {
                    PlayerMenu::Subtitles(SubtitlesView::Root)
                }
                PlayerMenu::Settings(v) if v != SettingsView::Root => {
                    PlayerMenu::Settings(SettingsView::Root)
                }
                _ => return None,
            };
            (parent == menu).then(|| submenu_key(prev)).flatten()
        });
        if let Some(key) = returning_from {
            let timer = Timeout::new(0, move || {
                if let Some(el) = menu_ref.try_get_untracked().flatten() {
                    let selector = format!("[data-submenu='{key}']:not([disabled])");
                    focus_initial_in(el.as_ref(), Some(selector.as_str()));
                }
            });
            let _ = focus_timer.try_set_value(Some(timer));
            return current;
        }
        let prefer = match menu {
            PlayerMenu::Subtitles(SubtitlesView::Root | SubtitlesView::Secondary)
            | PlayerMenu::Audio
            | PlayerMenu::Settings(
                SettingsView::Quality
                | SettingsView::Speed
                | SettingsView::Aspect
                | SettingsView::Version,
            ) => Some("[role='menuitemradio'][aria-checked='true'], [role='menuitemradio']"),
            PlayerMenu::Settings(SettingsView::Root) => Some("[role='menuitem']"),
            _ => None,
        };
        let timer = Timeout::new(0, move || {
            if let Some(el) = menu_ref.try_get_untracked().flatten() {
                focus_initial_in(el.as_ref(), prefer);
            }
        });
        let _ = focus_timer.try_set_value(Some(timer));
        current
    });

    let back_to_settings = Callback::new(move |()| {
        ui.active_menu
            .set(Some(PlayerMenu::Settings(SettingsView::Root)));
    });
    let back_to_subtitles = Callback::new(move |()| {
        ui.active_menu
            .set(Some(PlayerMenu::Subtitles(SubtitlesView::Root)));
    });

    let on_key_down = move |ev: KeyboardEvent| {
        if ev.is_composing() {
            return;
        }
        let Some(el) = menu_ref.get_untracked() else {
            return;
        };
        if ev.key() == "Escape" {
            ev.prevent_default();
            ev.stop_propagation();
            // A held Esc steps back one level, not out of the menu and on to fullscreen.
            if ev.repeat() {
                return;
            }
            if !ui.menu_step_back() {
                ui.close_menu_for(true, Some(controller));
            }
            ui.bump_osd(controller);
            return;
        }
        trap_tab_focus(el.as_ref(), &ev);
        if handle_radiogroup_arrow_keys(&ev) {
            return;
        }
        handle_menu_arrow_keys(el.as_ref(), &ev);
        match ev.key().as_str() {
            "ArrowLeft" | "Backspace" => {
                if ui.menu_step_back() {
                    ev.prevent_default();
                }
            }
            "ArrowRight" => {
                if let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) {
                    if let Ok(Some(row)) = target.closest("[data-opens-submenu='true']") {
                        if let Ok(btn) = row.dyn_into::<HtmlElement>() {
                            ev.prevent_default();
                            btn.click();
                        }
                    }
                }
            }
            _ => {}
        }
    };

    let on_drag_pointer_down = move |ev: PointerEvent| {
        if !is_portrait_bottom_sheet() {
            return;
        }
        if ev.button() != 0 && ev.pointer_type() == "mouse" {
            return;
        }
        let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
            return;
        };
        // Only start a swipe-down from the grip or non-button header area.
        let in_drag_zone = target
            .closest(".mh-player-sheet-grip, .mh-player-menu-head")
            .ok()
            .flatten()
            .is_some();
        let on_button = target.closest("button").ok().flatten().is_some();
        if !in_drag_zone || on_button {
            return;
        }
        if let Some(menu_el) = menu_ref.get_untracked() {
            let _ = menu_el.set_pointer_capture(ev.pointer_id());
        }
        drag_state.with_value(|c| c.set(Some((ev.pointer_id(), f64::from(ev.client_y())))));
        drag_offset_y.set(0.0);
    };

    let on_drag_pointer_move = move |ev: PointerEvent| {
        if let Some((pid, start_y)) = drag_state.with_value(Cell::get) {
            if pid == ev.pointer_id() {
                let dy = (f64::from(ev.client_y()) - start_y).max(0.0);
                drag_offset_y.set(dy);
            }
        }
    };

    let finish_drag = move |ev: PointerEvent, allow_dismiss: bool| {
        if let Some((pid, start_y)) = drag_state.with_value(Cell::get) {
            if pid == ev.pointer_id() {
                drag_state.with_value(|c| c.set(None));
                if let Some(menu_el) = menu_ref.get_untracked() {
                    let _ = menu_el.release_pointer_capture(pid);
                }
                let dy = (f64::from(ev.client_y()) - start_y).max(0.0);
                drag_offset_y.set(0.0);
                if allow_dismiss && dy >= SHEET_DISMISS_DRAG_PX {
                    ui.close_menu_for(false, Some(controller));
                }
            }
        }
    };

    view! {
        {move || {
            let menu = ui.active_menu.get()?;
            let is_wide = matches!(
                menu,
                PlayerMenu::Subtitles(SubtitlesView::Style)
                    | PlayerMenu::Settings(SettingsView::Segments)
            );
            Some(view! {
                <div class="mh-player-menu-layer">
                    <div
                        class="mh-player-scrim mh-player-scrim--mobile"
                        aria-hidden="true"
                        on:click=move |_| ui.close_menu_for(false, Some(controller))
                    ></div>
                    <div
                        id="mhp-active-menu"
                        node_ref=menu_ref
                        class=if is_wide {
                            "mh-player-menu mh-player-menu--wide"
                        } else {
                            "mh-player-menu"
                        }
                        role="dialog"
                        aria-modal=move || ui.compact_viewport.get().then_some("true")
                        aria-label=menu_aria_label(menu)
                        data-has-panel=move || ui.active_panel.get().is_some().to_string()
                        style:right=menu_anchor_right
                        style:transform=move || {
                            let dy = drag_offset_y.get();
                            if dy > 0.5 {
                                format!("translateY({dy:.0}px)")
                            } else {
                                String::new()
                            }
                        }
                        on:keydown=on_key_down
                        on:pointerdown=on_drag_pointer_down
                        on:pointermove=on_drag_pointer_move
                        on:pointerup=move |ev: PointerEvent| finish_drag(ev, true)
                        on:pointercancel=move |ev: PointerEvent| finish_drag(ev, false)
                    >
                        <span class="mh-player-sheet-grip" aria-hidden="true"></span>
                        {match menu {
                            PlayerMenu::Subtitles(SubtitlesView::Root) => {
                                view! { <SubtitlesMenu controller=controller ui=ui /> }.into_any()
                            }
                            PlayerMenu::Subtitles(SubtitlesView::Style) => {
                                view! { <SubtitleStyleSubmenu controller=controller ui=ui back=back_to_subtitles /> }.into_any()
                            }
                            PlayerMenu::Subtitles(SubtitlesView::Offset) => {
                                view! { <SubtitleOffsetSubmenu controller=controller ui=ui back=back_to_subtitles /> }.into_any()
                            }
                            PlayerMenu::Subtitles(SubtitlesView::Secondary) => {
                                view! { <SecondarySubtitleSubmenu controller=controller ui=ui back=back_to_subtitles /> }.into_any()
                            }
                            PlayerMenu::Audio => {
                                view! { <AudioMenu controller=controller ui=ui /> }.into_any()
                            }
                            PlayerMenu::Settings(SettingsView::Root) => {
                                view! { <SettingsRoot controller=controller ui=ui /> }.into_any()
                            }
                            PlayerMenu::Settings(SettingsView::Quality) => {
                                view! { <QualitySubmenu controller=controller ui=ui back=back_to_settings /> }.into_any()
                            }
                            PlayerMenu::Settings(SettingsView::Speed) => {
                                view! { <SpeedSubmenu controller=controller ui=ui back=back_to_settings /> }.into_any()
                            }
                            PlayerMenu::Settings(SettingsView::Aspect) => {
                                view! { <AspectSubmenu controller=controller ui=ui back=back_to_settings /> }.into_any()
                            }
                            PlayerMenu::Settings(SettingsView::Version) => {
                                view! { <VersionSubmenu controller=controller ui=ui back=back_to_settings /> }.into_any()
                            }
                            PlayerMenu::Settings(SettingsView::SkipLengths) => {
                                view! { <SkipLengthsSubmenu controller=controller ui=ui back=back_to_settings /> }.into_any()
                            }
                            PlayerMenu::Settings(SettingsView::Segments) => {
                                view! { <SegmentsSubmenu controller=controller ui=ui back=back_to_settings /> }.into_any()
                            }
                        }}
                    </div>
                </div>
            })
        }}
    }
}
