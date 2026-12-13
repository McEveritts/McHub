//! Shared AetherFlow UI v2 ("Softened A") primitive components for McHub.

use leptos::prelude::*;
use mchub_models::{MediaItem, MediaKind, MediaRef, UserSummary};

use crate::api::{clean_display_name, initials};
use crate::icons::{Icon, IconName};

fn media_kind_icon(kind: MediaKind) -> IconName {
    match kind {
        MediaKind::Movie => IconName::Film,
        MediaKind::Series | MediaKind::Episode => IconName::Tv,
        MediaKind::LiveTv => IconName::Radio,
        MediaKind::General => IconName::Tag,
    }
}

#[component]
pub fn Chip(
    #[prop(optional, into)] tone: String,
    #[prop(optional)] small: bool,
    #[prop(optional)] xs: bool,
    #[prop(optional, into)] class: String,
    children: Children,
) -> impl IntoView {
    let mut cls = String::from("af-v2-chip");
    if small {
        cls.push_str(" af-v2-chip--sm");
    }
    if xs {
        cls.push_str(" af-v2-chip--xs");
    }
    if !class.is_empty() {
        cls.push(' ');
        cls.push_str(&class);
    }
    let tone_attr = (!tone.is_empty()).then_some(tone);
    view! {
        <span class=cls data-tone=tone_attr>
            {children()}
        </span>
    }
}

#[component]
pub fn Dot(#[prop(optional, into)] tone: String) -> impl IntoView {
    let tone_attr = (!tone.is_empty()).then_some(tone);
    view! { <span class="af-v2-dot" data-tone=tone_attr aria-hidden="true"></span> }
}

#[component]
pub fn Callout(
    #[prop(into)] tone: String,
    #[prop(into)] title: String,
    #[prop(optional, into)] body: String,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    let icon = match tone.as_str() {
        "ok" => IconName::ShieldCheck,
        "warn" => IconName::TriangleAlert,
        "bad" => IconName::CircleAlert,
        _ => IconName::Info,
    };
    let role = if tone == "bad" { "alert" } else { "status" };
    view! {
        <div class="af-v2-callout" data-tone=tone role=role>
            <span class="af-v2-callout-icon">
                <Icon name=icon />
            </span>
            <div class="af-v2-callout-content">
                <div class="af-v2-callout-title">{title}</div>
                {(!body.is_empty()).then(|| view! { <div class="af-v2-callout-body">{body}</div> })}
                {children.map(|c| view! { <div class="af-v2-callout-actions">{c()}</div> })}
            </div>
        </div>
    }
}

#[component]
pub fn EmptyState(
    icon: IconName,
    #[prop(into)] title: String,
    #[prop(into)] hint: String,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    view! {
        <div class="af-v2-empty">
            <div class="af-v2-empty-icon">
                <Icon name=icon class="af-icon--lg" />
            </div>
            <div class="af-v2-empty-title">{title}</div>
            <p class="af-v2-empty-hint">{hint}</p>
            {children.map(|c| view! { <div class="af-v2-callout-actions">{c()}</div> })}
        </div>
    }
}

#[component]
pub fn Avatar(user: UserSummary, #[prop(optional)] size: &'static str) -> impl IntoView {
    let cls = match size {
        "sm" => "af-v2-avatar af-v2-avatar--sm",
        "lg" => "af-v2-avatar af-v2-avatar--lg",
        _ => "af-v2-avatar",
    };
    let raw_label = if !user.display_name.trim().is_empty() {
        user.display_name.clone()
    } else {
        user.username.clone()
    };
    let label = clean_display_name(&raw_label);
    let text = initials(&label);
    let src = if user.has_avatar {
        user.avatar_url.filter(|u| !u.trim().is_empty())
    } else {
        None
    };
    let img_failed = RwSignal::new(false);

    let span_title = label.clone();

    view! {
        <span class=cls title=span_title>
            {move || match (&src, img_failed.get()) {
                (Some(url), false) => view! {
                    <img
                        class="af-v2-avatar-img"
                        src=url.clone()
                        alt=label.clone()
                        loading="lazy"
                        on:error=move |_| img_failed.set(true)
                    />
                }
                .into_any(),
                _ => view! { <span>{text.clone()}</span> }.into_any(),
            }}
        </span>
    }
}

/// KPI tile: 12px faint label, 24px tabular value (optionally led by a status
/// dot), and a muted meta line. With `on_click` the same layout renders as a
/// semantic `<button>` with a quiet chevron cue, so there is no layout shift.
#[component]
pub fn KpiTile(
    #[prop(into)] label: String,
    #[prop(into)] value: Signal<String>,
    #[prop(optional, into)] unit: String,
    #[prop(optional, into)] meta: Signal<String>,
    #[prop(optional, into)] tone: Signal<String>,
    #[prop(optional)] dot: bool,
    #[prop(optional)] pressed: Option<Signal<bool>>,
    #[prop(optional)] on_click: Option<Callback<()>>,
) -> impl IntoView {
    let has_unit = !unit.is_empty();
    let tone_attr = move || {
        let t = tone.get();
        (!t.is_empty()).then_some(t)
    };
    let interactive = on_click.is_some();
    let content = view! {
        <span class="af-v2-tile-head">
            <span class="af-v2-tile-label">{label}</span>
            {interactive.then(|| view! {
                <span class="af-v2-tile-cue">
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </span>
            })}
        </span>
        <span class="af-v2-tile-val-row">
            {dot.then(|| view! {
                <span class="af-v2-dot af-v2-tile-dot" data-tone=tone_attr aria-hidden="true"></span>
            })}
            <span class="af-v2-tile-value">{move || value.get()}</span>
            {has_unit.then(|| view! { <span class="af-v2-tile-unit">{unit.clone()}</span> })}
        </span>
        {move || {
            let m = meta.get();
            (!m.is_empty()).then(|| view! { <span class="af-v2-tile-meta">{m}</span> })
        }}
    };
    match on_click {
        Some(cb) => view! {
            <button
                type="button"
                class="af-v2-tile af-v2-tile--interactive"
                data-tone=tone_attr
                aria-pressed=move || pressed.map(|p| p.get().to_string())
                on:click=move |_| cb.run(())
            >
                {content}
            </button>
        }
        .into_any(),
        None => view! {
            <div class="af-v2-tile" data-tone=tone_attr>
                {content}
            </div>
        }
        .into_any(),
    }
}

#[component]
pub fn MediaTagChip(
    media: MediaRef,
    #[prop(optional)] on_remove: Option<Callback<()>>,
) -> impl IntoView {
    let icon = media_kind_icon(media.kind);
    let kind_label = media.kind.label();
    let title_text = match (
        media.year,
        media.subtitle.as_deref().filter(|s| !s.trim().is_empty()),
    ) {
        (Some(year), Some(sub)) => format!("{} ({year}) · {sub}", media.title),
        (Some(year), None) => format!("{} ({year})", media.title),
        (None, Some(sub)) => format!("{} · {sub}", media.title),
        (None, None) => media.title.clone(),
    };

    let title_attr = title_text.clone();
    let search_title = media.title.clone();

    match on_remove {
        Some(cb) => view! {
            <span class="mh-media-tag">
                <Icon name=icon class="af-icon--sm" />
                <span class="mh-media-tag-kind">{kind_label}</span>
                <span class="mh-media-tag-title" title=title_attr>{title_text}</span>
                <button
                    type="button"
                    class="mh-media-tag-remove"
                    aria-label="Remove tagged media"
                    on:click=move |_| cb.run(())
                >
                    <Icon name=IconName::X class="af-icon--sm" />
                </button>
            </span>
        }
        .into_any(),
        None => {
            let ctx = crate::app();
            let requests_target = if media.item_id.is_none() {
                media.tmdb_id.map(|tmdb_id| {
                    let kind_slug = match media.kind {
                        MediaKind::Movie => "movie",
                        _ => "tv",
                    };
                    format!("/requests/{kind_slug}/{tmdb_id}")
                })
            } else {
                None
            };
            let (aria_label, btn_title) = if requests_target.is_some() {
                (
                    format!("View {title_text} in Requests"),
                    format!("View {} in Requests", search_title),
                )
            } else {
                (
                    format!("Find {title_text} in library"),
                    format!("Search library for {}", search_title),
                )
            };
            view! {
                <button
                    type="button"
                    class="mh-media-tag mh-media-tag--link"
                    aria-label=aria_label
                    title=btn_title
                    on:click=move |_| {
                        if let Some(target) = requests_target.as_deref() {
                            ctx.navigate(target);
                            return;
                        }
                        let q = search_title.clone();
                        ctx.workspace_state.update(|ws| {
                            ws.home_search_query = q.clone();
                            ws.home_search_kind = String::new();
                        });
                        let mut patch = ctx.new_workspace_patch();
                        patch.home_search_query = Some(q.clone());
                        patch.home_search_kind = Some(String::new());
                        patch.last_path = Some("/".to_string());
                        patch.last_activity_summary = Some(format!("Searching “{q}”"));
                        ctx.push_workspace_patch(patch);
                        ctx.navigate(&format!("/?q={}", crate::api::encode_uri_component(&q)));
                    }
                >
                    <Icon name=icon class="af-icon--sm" />
                    <span class="mh-media-tag-kind">{kind_label}</span>
                    <span class="mh-media-tag-title" title=title_attr>{title_text}</span>
                </button>
            }
            .into_any()
        }
    }
}

#[component]
pub fn PosterThumb(
    item: MediaItem,
    #[prop(optional)] wide: bool,
    /// Optional flat overlays (corner `.mh-poster-tag`, flush progress bar).
    #[prop(optional)]
    children: Option<Children>,
) -> impl IntoView {
    let cls = if wide {
        "mh-poster mh-poster--wide"
    } else {
        "mh-poster"
    };
    let src = item.image_url.filter(|u| !u.trim().is_empty());
    let alt = item.title.clone();
    let icon = media_kind_icon(item.kind);
    let kind_label = item.kind.label();
    let img_failed = RwSignal::new(false);

    view! {
        <div class=cls>
            {move || match (&src, img_failed.get()) {
                (Some(url), false) => view! {
                    <img
                        class="mh-poster-img"
                        src=url.clone()
                        alt=alt.clone()
                        loading="lazy"
                        on:error=move |_| img_failed.set(true)
                    />
                }
                .into_any(),
                _ => view! {
                    <div class="mh-poster-fallback">
                        <Icon name=icon class="af-icon--lg" />
                        <span>{kind_label}</span>
                    </div>
                }
                .into_any(),
            }}
            {children.map(|c| c())}
        </div>
    }
}

/// Bare instance host (`hub.example.com`) derived from the configured public URL,
/// falling back to the browser location while config is still loading.
/// Returns `(label, is_hostname)` so prose fallbacks (`"Family Media Hub"`) use
/// UI sans-serif instead of monospace.
pub fn instance_host_info(public_url: Option<&str>) -> (String, bool) {
    let from_cfg = public_url
        .map(|raw| {
            let trimmed = raw.trim();
            let without_scheme = trimmed
                .strip_prefix("https://")
                .or_else(|| trimmed.strip_prefix("http://"))
                .unwrap_or(trimmed);
            without_scheme
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("")
                .to_string()
        })
        .filter(|h| !h.is_empty());
    let host = from_cfg.or_else(|| {
        web_sys::window()
            .and_then(|w| w.location().host().ok())
            .filter(|h| !h.is_empty())
    });
    match host {
        Some(h) => {
            let lower = h.to_ascii_lowercase();
            if lower.starts_with("127.0.0.1")
                || lower.starts_with("localhost")
                || lower.starts_with("0.0.0.0")
                || lower.starts_with("[::1]")
            {
                ("Family Media Hub".to_string(), false)
            } else {
                (h, true)
            }
        }
        None => ("Family Media Hub".to_string(), false),
    }
}

/// Bare instance host label string helper.
pub fn instance_host_label(public_url: Option<&str>) -> String {
    instance_host_info(public_url).0
}
