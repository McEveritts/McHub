//! Shared AetherFlow UI v2 ("Softened A") primitive components for McHub.

use leptos::prelude::*;
use mchub_models::text::strip_prefix_ci;
use mchub_models::{MediaItem, MediaKind, MediaRef, UserSummary};

use crate::api::{clean_display_name, initials};
use crate::icons::{Icon, IconName};

fn media_kind_icon(kind: MediaKind) -> IconName {
    match kind {
        MediaKind::Movie => IconName::Film,
        MediaKind::Series | MediaKind::Episode => IconName::Tv,
        MediaKind::LiveTv => IconName::Radio,
        MediaKind::YouTube => IconName::Play,
        MediaKind::Music => IconName::Music,
        MediaKind::General | MediaKind::Unknown => IconName::Tag,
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
    // The status dot leads the label, so every tile's figure starts on the same
    // left edge whether or not it carries a dot.
    let content = view! {
        <span class="af-v2-tile-head">
            <span class="af-v2-tile-label">
                {dot.then(|| view! {
                    <span class="af-v2-dot af-v2-tile-dot" data-tone=tone_attr aria-hidden="true"></span>
                })}
                {label}
            </span>
            {interactive.then(|| view! {
                <span class="af-v2-tile-cue">
                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                </span>
            })}
        </span>
        <span class="af-v2-tile-val-row">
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

/// Whether `url` points to a YouTube host over HTTP(S) with a non-empty path.
pub(crate) fn is_youtube_url(url: &str) -> bool {
    if url.is_empty()
        || url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        || url.chars().any(char::is_whitespace)
    {
        return false;
    }
    let Some(without_scheme) =
        strip_prefix_ci(url, "https://").or_else(|| strip_prefix_ci(url, "http://"))
    else {
        return false;
    };
    let Some((authority, rest)) = without_scheme.split_once('/') else {
        return false;
    };
    if rest.is_empty() || authority.contains('@') {
        return false;
    }
    matches!(
        authority.to_ascii_lowercase().as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtu.be"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com"
    )
}

/// Where a remote trailer URL should open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RemoteTrailerTarget {
    /// Opens inside McHub's native YouTube player (`/youtube/watch?v=...` or `/youtube/shorts/...`).
    NativeTube { href: String },
    /// Opens an external URL in a new browser tab (`is_youtube` preserves the
    /// "YouTube trailer" label when native YouTube is unavailable or the URL
    /// is not a single playable video).
    External { href: String, is_youtube: bool },
}

/// Converts a single YouTube video or Short URL into McHub's canonical in-app
/// `/youtube/watch?v=...` (or `/youtube/shorts/...`) path.
///
/// Drops any `list=` or `party=` query parameters so a trailer opens cleanly as
/// a single video rather than replacing the queue or joining a watch party.
pub(crate) fn native_youtube_trailer_href(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.contains(|c: char| {
            c.is_whitespace()
                || c.is_control()
                || matches!(
                    c,
                    '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\' | '`'
                )
        })
        || !is_youtube_url(trimmed)
    {
        return None;
    }
    match crate::tube::routing::youtube_url_to_view(trimmed)? {
        crate::tube::TubeView::Watch {
            video_id,
            start_secs,
            is_short,
            ..
        } => Some(
            crate::tube::TubeView::Watch {
                video_id,
                start_secs,
                playlist_id: None,
                party_code: None,
                is_short,
            }
            .to_href(),
        ),
        _ => None,
    }
}

/// Resolves a validated remote trailer URL to McHub's native YouTube player when
/// native YouTube is enabled and allowed for the current account and the URL
/// points to a playable YouTube video/Short; otherwise falls back to an external
/// new-tab link.
pub(crate) fn resolve_remote_trailer_target(
    url: &str,
    tube_available: bool,
) -> RemoteTrailerTarget {
    let trimmed = url.trim();
    let is_yt = is_youtube_url(trimmed);
    if tube_available && is_yt {
        if let Some(href) = native_youtube_trailer_href(trimmed) {
            return RemoteTrailerTarget::NativeTube { href };
        }
    }
    RemoteTrailerTarget::External {
        href: trimmed.to_string(),
        is_youtube: is_yt,
    }
}

/// Whether a `MediaKind` can open inside McHub's native `/watch/{id}` player.
pub(crate) fn is_playable_media_kind(kind: MediaKind) -> bool {
    matches!(
        kind,
        MediaKind::Movie | MediaKind::Series | MediaKind::Episode | MediaKind::LiveTv
    )
}

/// Build a validated in-app `/watch/{id}` path when `item_id` passes
/// [`mchub_models::is_safe_media_id`] and `kind` is playable.
pub(crate) fn playable_watch_path(item_id: Option<&str>, kind: MediaKind) -> Option<String> {
    if !is_playable_media_kind(kind) {
        return None;
    }
    let id = item_id?;
    if !mchub_models::is_safe_media_id(id) {
        return None;
    }
    Some(format!("/watch/{id}"))
}

/// Preserve native browser behavior for modified or non-primary clicks on SPA links.
pub(crate) fn is_plain_primary_click(ev: &leptos::ev::MouseEvent) -> bool {
    ev.button() == 0 && !ev.meta_key() && !ev.ctrl_key() && !ev.shift_key() && !ev.alt_key()
}

pub(crate) fn format_media_tag_title(media: &MediaRef) -> String {
    match (
        media.year,
        media.subtitle.as_deref().filter(|s| !s.trim().is_empty()),
    ) {
        (Some(year), Some(sub)) => format!("{} ({year}) · {sub}", media.title),
        (Some(year), None) => format!("{} ({year})", media.title),
        (None, Some(sub)) => format!("{} · {sub}", media.title),
        (None, None) => media.title.clone(),
    }
}

/// Resolved click/interaction behavior for [`MediaTagChip`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MediaTagAction {
    /// Composer attachment preview with an explicit remove control (non-navigating).
    Removable,
    /// Caller-provided explicit click callback (non-navigating).
    CustomCallback,
    /// Direct native player entry point (`/watch/{id}`) for a validated playable item.
    Watch { item_id: String, path: String },
    /// Library Title Detail page (`/library/title/{id}`) for a validated series, so a chat tag
    /// opens the show's seasons and episodes instead of starting Next Up playback.
    LibraryTitle { path: String },
    /// Native Requests title page (`/requests/{movie|tv}/{tmdb_id}`) for TMDB-tagged media
    /// that is not in the library yet (no `item_id`).
    Requests { path: String },
    /// Music item shared in chat (`/music/track/...`, `/music/album/...`, `/music/artist/...`, `/music/playlist/...`).
    Music { path: String },
    /// Fallback library search (`/?q=...`) when `item_id` is absent/unsafe or kind is non-playable.
    LibrarySearch { query: String },
}

pub(crate) fn resolve_media_tag_action(
    media: &MediaRef,
    has_on_remove: bool,
    has_on_click: bool,
) -> MediaTagAction {
    if has_on_remove {
        return MediaTagAction::Removable;
    }
    if has_on_click {
        return MediaTagAction::CustomCallback;
    }
    if media.kind == MediaKind::Music {
        if let Some(path) = media
            .item_id
            .as_deref()
            .and_then(mchub_models::music_media_item_href)
        {
            return MediaTagAction::Music { path };
        }
    }
    if media.kind == MediaKind::Series {
        if let Some(id) = media
            .item_id
            .as_deref()
            .filter(|id| mchub_models::is_safe_media_id(id))
        {
            return MediaTagAction::LibraryTitle {
                path: crate::pages::library::title_href(id),
            };
        }
    }
    if let Some(path) = playable_watch_path(media.item_id.as_deref(), media.kind) {
        if let Some(item_id) = media.item_id.as_deref() {
            return MediaTagAction::Watch {
                item_id: item_id.to_string(),
                path,
            };
        }
    }
    if media.item_id.is_none() {
        if let Some(tmdb_id) = media.tmdb_id {
            let kind_slug = match media.kind {
                MediaKind::Movie => "movie",
                _ => "tv",
            };
            return MediaTagAction::Requests {
                path: format!("/requests/{kind_slug}/{tmdb_id}"),
            };
        }
    }
    MediaTagAction::LibrarySearch {
        query: media.title.clone(),
    }
}

pub(crate) fn media_tag_aria_label(title_text: &str, action: &MediaTagAction) -> String {
    let clean = title_text.trim();
    match action {
        MediaTagAction::Watch { .. } => {
            if clean.is_empty() {
                "Watch in McHub".to_string()
            } else {
                format!("Watch {clean} in McHub")
            }
        }
        MediaTagAction::LibraryTitle { .. } => {
            if clean.is_empty() {
                "Open in Library".to_string()
            } else {
                format!("Open {clean} in Library")
            }
        }
        MediaTagAction::Requests { .. } => {
            if clean.is_empty() {
                "View in Requests".to_string()
            } else {
                format!("View {clean} in Requests")
            }
        }
        MediaTagAction::Music { .. } => {
            if clean.is_empty() {
                "Open in Music".to_string()
            } else {
                format!("Open {clean} in Music")
            }
        }
        MediaTagAction::LibrarySearch { .. } => {
            if clean.is_empty() {
                "Find in library".to_string()
            } else {
                format!("Find {clean} in library")
            }
        }
        MediaTagAction::CustomCallback | MediaTagAction::Removable => clean.to_string(),
    }
}

pub(crate) fn media_tag_tooltip(title_text: &str, action: &MediaTagAction) -> String {
    let clean = title_text.trim();
    match action {
        MediaTagAction::Watch { .. } => {
            if clean.is_empty() {
                "Watch in McHub".to_string()
            } else {
                format!("Watch {clean} in McHub")
            }
        }
        MediaTagAction::LibraryTitle { .. } => {
            if clean.is_empty() {
                "Open in Library".to_string()
            } else {
                format!("Open {clean} in Library")
            }
        }
        MediaTagAction::Requests { .. } => {
            if clean.is_empty() {
                "View in Requests".to_string()
            } else {
                format!("View {clean} in Requests")
            }
        }
        MediaTagAction::Music { .. } => {
            if clean.is_empty() {
                "Open in Music".to_string()
            } else {
                format!("Open {clean} in Music")
            }
        }
        MediaTagAction::LibrarySearch { query } => {
            let label = if clean.is_empty() {
                query.trim()
            } else {
                clean
            };
            if label.is_empty() {
                "Search library".to_string()
            } else {
                format!("Search library for {label}")
            }
        }
        MediaTagAction::CustomCallback | MediaTagAction::Removable => clean.to_string(),
    }
}

#[component]
pub fn MediaTagChip(
    media: MediaRef,
    #[prop(optional)] on_remove: Option<Callback<()>>,
    #[prop(optional)] on_click: Option<Callback<()>>,
) -> impl IntoView {
    let icon = media_kind_icon(media.kind);
    let kind_label = media.kind.label();
    let title_text = format_media_tag_title(&media);
    let action = resolve_media_tag_action(&media, on_remove.is_some(), on_click.is_some());
    let aria_label = media_tag_aria_label(&title_text, &action);
    let tooltip = media_tag_tooltip(&title_text, &action);

    match action {
        MediaTagAction::Removable => {
            let cb = on_remove.expect("Removable action requires on_remove callback");
            let title_attr = title_text.clone();
            view! {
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
            .into_any()
        }
        MediaTagAction::CustomCallback => {
            let cb = on_click.expect("CustomCallback action requires on_click callback");
            view! {
                <button
                    type="button"
                    class="mh-media-tag mh-media-tag--link"
                    aria-label=aria_label
                    title=tooltip
                    on:click=move |_| cb.run(())
                >
                    <Icon name=icon class="af-icon--sm" />
                    <span class="mh-media-tag-kind">{kind_label}</span>
                    <span class="mh-media-tag-title">{title_text}</span>
                </button>
            }
            .into_any()
        }
        MediaTagAction::Watch { item_id, path } => {
            let ctx = crate::app();
            view! {
                <a
                    href=path
                    class="mh-media-tag mh-media-tag--link"
                    aria-label=aria_label
                    title=tooltip
                    on:click=move |ev: web_sys::MouseEvent| {
                        if is_plain_primary_click(&ev) {
                            ev.prevent_default();
                            ctx.open_watch(&item_id);
                        }
                    }
                >
                    <Icon name=icon class="af-icon--sm" />
                    <span class="mh-media-tag-kind">{kind_label}</span>
                    <span class="mh-media-tag-title">{title_text}</span>
                    <Icon name=IconName::Play class="af-icon--sm" />
                </a>
            }
            .into_any()
        }
        MediaTagAction::LibraryTitle { path } => {
            let ctx = crate::app();
            let target = path.clone();
            view! {
                <a
                    href=path
                    class="mh-media-tag mh-media-tag--link"
                    aria-label=aria_label
                    title=tooltip
                    on:click=move |ev: web_sys::MouseEvent| {
                        if is_plain_primary_click(&ev) {
                            ev.prevent_default();
                            crate::pages::library::remember_title_origin(&ctx.path.get_untracked());
                            ctx.navigate(&target);
                        }
                    }
                >
                    <Icon name=icon class="af-icon--sm" />
                    <span class="mh-media-tag-kind">{kind_label}</span>
                    <span class="mh-media-tag-title">{title_text}</span>
                </a>
            }
            .into_any()
        }
        MediaTagAction::Music { path } => {
            view! { <crate::music::social::MusicChatCard media=media path=path /> }.into_any()
        }
        MediaTagAction::Requests { path } => {
            let ctx = crate::app();
            let target = path.clone();
            view! {
                <a
                    href=path
                    class="mh-media-tag mh-media-tag--link"
                    aria-label=aria_label
                    title=tooltip
                    on:click=move |ev: web_sys::MouseEvent| {
                        if is_plain_primary_click(&ev) {
                            ev.prevent_default();
                            ctx.navigate(&target);
                        }
                    }
                >
                    <Icon name=icon class="af-icon--sm" />
                    <span class="mh-media-tag-kind">{kind_label}</span>
                    <span class="mh-media-tag-title">{title_text}</span>
                </a>
            }
            .into_any()
        }
        MediaTagAction::LibrarySearch { query } => {
            let ctx = crate::app();
            view! {
                <button
                    type="button"
                    class="mh-media-tag mh-media-tag--link"
                    aria-label=aria_label
                    title=tooltip
                    on:click=move |_| {
                        let q = query.clone();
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
                    <span class="mh-media-tag-title">{title_text}</span>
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_media(kind: MediaKind, item_id: Option<&str>) -> MediaRef {
        MediaRef {
            item_id: item_id.map(str::to_string),
            title: "Severance".to_string(),
            kind,
            subtitle: Some("S02E01".to_string()),
            year: Some(2025),
            tmdb_id: None,
        }
    }

    #[test]
    fn playable_media_kinds_match_native_player_contract() {
        assert!(is_playable_media_kind(MediaKind::Movie));
        assert!(is_playable_media_kind(MediaKind::Series));
        assert!(is_playable_media_kind(MediaKind::Episode));
        assert!(is_playable_media_kind(MediaKind::LiveTv));
        assert!(!is_playable_media_kind(MediaKind::General));
    }

    #[test]
    fn playable_watch_path_accepts_safe_ids_for_all_playable_kinds() {
        let valid_ids = [
            "b778646b861175bb94a71cdc9bb5561f",
            "b778646b-8611-75bb-94a7-1cdc9bb5561f",
            "demo-movie-1",
            "demo_ep_2",
            "A",
        ];
        let max_len_id = "a".repeat(64);
        for kind in [
            MediaKind::Movie,
            MediaKind::Series,
            MediaKind::Episode,
            MediaKind::LiveTv,
        ] {
            for id in valid_ids {
                assert_eq!(
                    playable_watch_path(Some(id), kind),
                    Some(format!("/watch/{id}")),
                    "expected playable watch path for {kind:?} / {id}"
                );
            }
            assert_eq!(
                playable_watch_path(Some(&max_len_id), kind),
                Some(format!("/watch/{max_len_id}"))
            );
        }
    }

    #[test]
    fn playable_watch_path_rejects_non_playable_missing_and_unsafe_ids() {
        assert_eq!(
            playable_watch_path(Some("b778646b861175bb94a71cdc9bb5561f"), MediaKind::General),
            None
        );
        assert_eq!(playable_watch_path(None, MediaKind::Movie), None);

        let too_long = "a".repeat(65);
        let unsafe_ids = [
            "",
            " ",
            "   ",
            " abc123",
            "abc123 ",
            "abc 123",
            "abc\t123",
            "abc\n123",
            "abc\r123",
            "..",
            "../etc/passwd",
            "a/../b",
            "item.mp4",
            "a/b",
            "/watch/abc",
            "//evil.example",
            r"a\b",
            "id?start=resume",
            "id?t=10",
            "id&x=1",
            "id#fragment",
            "id%2f..%2fetc",
            "%2e%2e",
            "javascript:alert(1)",
            "https://evil.example/x",
            "<script>",
            "abc\0def",
            "café",
            "id\u{200b}",
            too_long.as_str(),
        ];

        for bad in unsafe_ids {
            for kind in [
                MediaKind::Movie,
                MediaKind::Series,
                MediaKind::Episode,
                MediaKind::LiveTv,
                MediaKind::General,
            ] {
                assert_eq!(
                    playable_watch_path(Some(bad), kind),
                    None,
                    "unsafe id `{bad:?}` for {kind:?} must be rejected"
                );
            }
        }
    }

    #[test]
    fn resolve_media_tag_action_opens_watch_for_safe_playable_items_and_falls_back_to_search() {
        for kind in [MediaKind::Movie, MediaKind::Episode, MediaKind::LiveTv] {
            let media = sample_media(kind, Some("demo-item-42"));
            assert_eq!(
                resolve_media_tag_action(&media, false, false),
                MediaTagAction::Watch {
                    item_id: "demo-item-42".to_string(),
                    path: "/watch/demo-item-42".to_string(),
                }
            );
        }

        // Missing item_id falls back to library search.
        let no_id = sample_media(MediaKind::Movie, None);
        assert_eq!(
            resolve_media_tag_action(&no_id, false, false),
            MediaTagAction::LibrarySearch {
                query: "Severance".to_string(),
            }
        );

        // Unsafe item_id falls back to library search (never interpolates into /watch).
        for bad_id in ["../secret", "abc?t=1", "abc#top", "a/b", " abc ", ""] {
            let unsafe_media = sample_media(MediaKind::Movie, Some(bad_id));
            assert_eq!(
                resolve_media_tag_action(&unsafe_media, false, false),
                MediaTagAction::LibrarySearch {
                    query: "Severance".to_string(),
                },
                "unsafe id `{bad_id}` must fall back to library search"
            );
        }

        // Non-playable General kind falls back to library search even with a safe item_id.
        let general = sample_media(MediaKind::General, Some("demo-item-42"));
        assert_eq!(
            resolve_media_tag_action(&general, false, false),
            MediaTagAction::LibrarySearch {
                query: "Severance".to_string(),
            }
        );
    }

    #[test]
    fn resolve_media_tag_action_opens_library_title_for_series() {
        let series = sample_media(MediaKind::Series, Some("demo-show-severance"));
        assert_eq!(
            resolve_media_tag_action(&series, false, false),
            MediaTagAction::LibraryTitle {
                path: "/library/title/demo-show-severance".to_string(),
            }
        );

        // Unsafe ids never reach the path and fall back to library search.
        let unsafe_series = sample_media(MediaKind::Series, Some("../secret"));
        assert_eq!(
            resolve_media_tag_action(&unsafe_series, false, false),
            MediaTagAction::LibrarySearch {
                query: "Severance".to_string(),
            }
        );

        // Remove/click callbacks keep precedence.
        assert_eq!(
            resolve_media_tag_action(&series, true, false),
            MediaTagAction::Removable
        );
        assert_eq!(
            resolve_media_tag_action(&series, false, true),
            MediaTagAction::CustomCallback
        );

        let action = MediaTagAction::LibraryTitle {
            path: "/library/title/demo-show-severance".into(),
        };
        assert_eq!(
            media_tag_aria_label("Severance (2022)", &action),
            "Open Severance (2022) in Library"
        );
        assert_eq!(media_tag_tooltip("  ", &action), "Open in Library");
    }

    #[test]
    fn resolve_media_tag_action_preserves_removable_and_explicit_callback_modes() {
        let playable = sample_media(MediaKind::Movie, Some("demo-movie-1"));

        // Explicit on_remove always keeps the chip non-navigating (and takes precedence).
        assert_eq!(
            resolve_media_tag_action(&playable, true, false),
            MediaTagAction::Removable
        );
        assert_eq!(
            resolve_media_tag_action(&playable, true, true),
            MediaTagAction::Removable
        );

        // Explicit on_click preserves non-navigating callback mode even for playable items.
        assert_eq!(
            resolve_media_tag_action(&playable, false, true),
            MediaTagAction::CustomCallback
        );
    }

    #[test]
    fn resolve_media_tag_action_routes_tmdb_only_media_to_requests() {
        // TMDB-tagged media that is not in the library opens its native Requests page.
        let mut movie = sample_media(MediaKind::Movie, None);
        movie.tmdb_id = Some(693134);
        assert_eq!(
            resolve_media_tag_action(&movie, false, false),
            MediaTagAction::Requests {
                path: "/requests/movie/693134".to_string(),
            }
        );
        let mut series = sample_media(MediaKind::Series, None);
        series.tmdb_id = Some(95396);
        assert_eq!(
            resolve_media_tag_action(&series, false, false),
            MediaTagAction::Requests {
                path: "/requests/tv/95396".to_string(),
            }
        );

        // A playable library item still opens the native player, even with a TMDB id.
        let mut in_library = sample_media(MediaKind::Movie, Some("demo-movie-1"));
        in_library.tmdb_id = Some(693134);
        assert!(matches!(
            resolve_media_tag_action(&in_library, false, false),
            MediaTagAction::Watch { .. }
        ));

        // Remove/click callbacks keep precedence over the Requests link.
        assert_eq!(
            resolve_media_tag_action(&movie, true, false),
            MediaTagAction::Removable
        );

        let requests_action = MediaTagAction::Requests {
            path: "/requests/movie/693134".into(),
        };
        assert_eq!(
            media_tag_aria_label("Dune (2024)", &requests_action),
            "View Dune (2024) in Requests"
        );
        assert_eq!(
            media_tag_tooltip("  ", &requests_action),
            "View in Requests"
        );
    }

    #[test]
    fn media_tag_formatting_and_accessible_labels_match_action_mode() {
        let full = sample_media(MediaKind::Episode, Some("ep-1"));
        let title_text = format_media_tag_title(&full);
        assert_eq!(title_text, "Severance (2025) · S02E01");

        let watch_action = MediaTagAction::Watch {
            item_id: "ep-1".into(),
            path: "/watch/ep-1".into(),
        };
        assert_eq!(
            media_tag_aria_label(&title_text, &watch_action),
            "Watch Severance (2025) · S02E01 in McHub"
        );
        assert_eq!(
            media_tag_tooltip(&title_text, &watch_action),
            "Watch Severance (2025) · S02E01 in McHub"
        );
        assert_eq!(media_tag_aria_label("   ", &watch_action), "Watch in McHub");

        let search_action = MediaTagAction::LibrarySearch {
            query: "Severance".into(),
        };
        assert_eq!(
            media_tag_aria_label(&title_text, &search_action),
            "Find Severance (2025) · S02E01 in library"
        );
        assert_eq!(
            media_tag_tooltip(&title_text, &search_action),
            "Search library for Severance (2025) · S02E01"
        );

        let no_sub = MediaRef {
            item_id: None,
            title: "Dune".into(),
            kind: MediaKind::Movie,
            subtitle: Some("   ".into()),
            year: Some(2024),
            tmdb_id: None,
        };
        assert_eq!(format_media_tag_title(&no_sub), "Dune (2024)");

        let plain = MediaRef {
            item_id: None,
            title: "News".into(),
            kind: MediaKind::LiveTv,
            subtitle: None,
            year: None,
            tmdb_id: None,
        };
        assert_eq!(format_media_tag_title(&plain), "News");
    }

    #[test]
    fn is_youtube_url_accepts_known_hosts_and_rejects_spoofs() {
        for ok in [
            "https://youtube.com/watch?v=Way9Dexny3w",
            "https://www.youtube.com/watch?v=Way9Dexny3w",
            "https://m.youtube.com/watch?v=Way9Dexny3w",
            "https://music.youtube.com/watch?v=Way9Dexny3w",
            "https://youtu.be/Way9Dexny3w",
            "https://youtube-nocookie.com/embed/Way9Dexny3w",
            "https://www.youtube-nocookie.com/embed/Way9Dexny3w",
            "HTTPS://WWW.YOUTUBE.COM/watch?v=Way9Dexny3w",
            "http://www.youtube.com/watch?v=Way9Dexny3w",
        ] {
            assert!(is_youtube_url(ok), "expected YouTube URL: {ok}");
        }

        for bad in [
            "https://www.youtube.com/",
            "https://vimeo.com/123456",
            "https://evil-youtube.com/watch?v=Way9Dexny3w",
            "https://www.youtube.com.evil.com/watch?v=Way9Dexny3w",
            "https://youtube.com@evil.com/watch?v=Way9Dexny3w",
            "https://www.youtube.com:8080/watch?v=Way9Dexny3w",
            "javascript:alert(1)",
            "https://www.youtube.com/watch?v=Way9Dexny3w extra",
            "https://www.youtube.com/watch?v=Way9Dexny3w\n",
            "http://été.fr/a",
            "Гостиная",
        ] {
            assert!(!is_youtube_url(bad), "expected non-YouTube URL: {bad}");
        }
    }

    #[test]
    fn resolve_remote_trailer_target_prefers_native_tube_when_available() {
        assert_eq!(
            resolve_remote_trailer_target("https://www.youtube.com/watch?v=Way9Dexny3w", true),
            RemoteTrailerTarget::NativeTube {
                href: "/youtube/watch?v=Way9Dexny3w".to_string(),
            }
        );
        assert_eq!(
            resolve_remote_trailer_target("https://youtu.be/Way9Dexny3w?t=45", true),
            RemoteTrailerTarget::NativeTube {
                href: "/youtube/watch?v=Way9Dexny3w&t=45".to_string(),
            }
        );
        assert_eq!(
            resolve_remote_trailer_target(
                "https://m.youtube.com/watch?v=Way9Dexny3w&list=PL590L5WQmH8dsxxjXuVgJ6&party=AB12CD",
                true
            ),
            RemoteTrailerTarget::NativeTube {
                href: "/youtube/watch?v=Way9Dexny3w".to_string(),
            }
        );
        assert_eq!(
            resolve_remote_trailer_target("https://www.youtube.com/embed/Way9Dexny3w", true),
            RemoteTrailerTarget::NativeTube {
                href: "/youtube/watch?v=Way9Dexny3w".to_string(),
            }
        );
        assert_eq!(
            resolve_remote_trailer_target(
                "https://www.youtube-nocookie.com/embed/Way9Dexny3w",
                true
            ),
            RemoteTrailerTarget::NativeTube {
                href: "/youtube/watch?v=Way9Dexny3w".to_string(),
            }
        );
        assert_eq!(
            resolve_remote_trailer_target("https://www.youtube.com/shorts/Way9Dexny3w", true),
            RemoteTrailerTarget::NativeTube {
                href: "/youtube/shorts/Way9Dexny3w".to_string(),
            }
        );
        assert_eq!(
            resolve_remote_trailer_target("https://vimeo.com/123456", true),
            RemoteTrailerTarget::External {
                href: "https://vimeo.com/123456".to_string(),
                is_youtube: false,
            }
        );
        assert_eq!(
            resolve_remote_trailer_target("https://www.youtube.com/@WarnerBros", true),
            RemoteTrailerTarget::External {
                href: "https://www.youtube.com/@WarnerBros".to_string(),
                is_youtube: true,
            }
        );
        assert_eq!(
            resolve_remote_trailer_target("https://www.youtube.com/watch?v=short", true),
            RemoteTrailerTarget::External {
                href: "https://www.youtube.com/watch?v=short".to_string(),
                is_youtube: true,
            }
        );
        assert_eq!(
            resolve_remote_trailer_target(
                "https://www.youtube.com/(https://youtu.be/Way9Dexny3w)",
                true
            ),
            RemoteTrailerTarget::External {
                href: "https://www.youtube.com/(https://youtu.be/Way9Dexny3w)".to_string(),
                is_youtube: true,
            }
        );

        assert_eq!(
            resolve_remote_trailer_target("https://www.youtube.com/watch?v=Way9Dexny3w", false),
            RemoteTrailerTarget::External {
                href: "https://www.youtube.com/watch?v=Way9Dexny3w".to_string(),
                is_youtube: true,
            }
        );
        assert_eq!(
            resolve_remote_trailer_target("https://vimeo.com/123456", false),
            RemoteTrailerTarget::External {
                href: "https://vimeo.com/123456".to_string(),
                is_youtube: false,
            }
        );
    }
}
