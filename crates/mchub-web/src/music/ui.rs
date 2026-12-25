//! Page building blocks shared by every Music page: page top, section heading, and the loading,
//! failed and offline states. Pages use these instead of building their own.

use leptos::prelude::*;

use crate::icons::{Icon, IconName};
use crate::music::music_ctx;
use crate::music::state::MusicLoadState;
use crate::pages::tube_views::go;

/// Page title with an optional line of facts ("57 songs") and the page's actions on the right.
#[component]
pub fn MusicPageHeader(
    #[prop(into)] title: Signal<String>,
    #[prop(optional, into)] facts: Option<Signal<String>>,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    view! {
        <header class="mu-top">
            <div class="mu-top-copy">
                <h1 class="mu-page-title">{move || title.get()}</h1>
                {facts.map(|facts| view! { <p class="mu-top-facts">{move || facts.get()}</p> })}
            </div>
            {children.map(|actions| view! { <div class="mu-top-actions">{actions()}</div> })}
        </header>
    }
}

/// Section heading. With `href` (another page) or `on_open` (the full list on this page) the heading
/// itself opens the full list; `linked` says whether there is more to see at all. `children` are the
/// controls at the right end (shelf arrows, Play).
#[component]
pub fn MusicSectionHead(
    #[prop(into)] title: String,
    #[prop(optional, into)] href: Option<String>,
    #[prop(optional, into)] on_open: Option<Callback<()>>,
    #[prop(optional, into)] linked: Option<Signal<bool>>,
    #[prop(optional, into)] facts: Option<String>,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    let app = crate::app();
    let heading = move || {
        let text = title.clone();
        if linked.is_some_and(|l| !l.get()) {
            return text.into_any();
        }
        let label = format!("{text}, see all");
        // The chevron never stands alone on a second line: it keeps to the last word.
        let split = text.rfind(' ').map_or(0, |i| i + 1);
        let inner = view! {
            <span>
                {text[..split].to_string()}
                <span class="mu-sec-end">
                    {text[split..].to_string()}
                    <Icon name=IconName::ChevronRight class="mu-sec-chevron" />
                </span>
            </span>
        };
        match (href.clone(), on_open) {
            (Some(href), _) => view! {
                <a class="mu-sec-link" href=href.clone() aria-label=label on:click=go(app, href)>
                    {inner}
                </a>
            }
            .into_any(),
            (None, Some(open)) => view! {
                <button
                    type="button"
                    class="mu-sec-link"
                    aria-label=label
                    on:click=move |_| open.run(())
                >
                    {inner}
                </button>
            }
            .into_any(),
            (None, None) => text.into_any(),
        }
    };
    view! {
        <div class="mu-sec-head">
            <div class="mu-sec-copy">
                <h2 class="mu-sec-title">{heading}</h2>
                {facts.map(|facts| view! { <p class="mu-sec-facts">{facts}</p> })}
            </div>
            {children.map(|controls| view! { <div class="mu-sec-controls">{controls()}</div> })}
        </div>
    }
}

/// The one "now playing" mark: three bars that move while the music plays and stand still while it
/// is paused. With `disc` they sit in a dark disc, for use in the middle of a cover.
#[component]
pub fn NowPlayingBars(
    #[prop(into)] playing: Signal<bool>,
    #[prop(optional)] disc: bool,
) -> impl IntoView {
    // The current song failed: bars would say that it plays.
    let failed = music_ctx().map(|music| {
        Memo::new(move |_| {
            music
                .load_state
                .with(|s| matches!(s, MusicLoadState::Failed(_)))
        })
    });
    let failed = move || failed.is_some_and(|f| f.get());
    view! {
        <span
            class=if disc { "mu-bars mu-bars--disc" } else { "mu-bars" }
            data-playing=move || (playing.get() && !failed()).to_string()
            data-failed=move || failed().to_string()
            aria-hidden="true"
        >
            {move || if failed() {
                view! { <Icon name=IconName::CircleAlert class="af-icon--sm" /> }.into_any()
            } else {
                view! { <span></span> <span></span> <span></span> }.into_any()
            }}
        </span>
    }
}

/// Which page the loading shapes stand in for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MusicLoadingKind {
    /// Shelves of covers below a heading each.
    Shelves,
    /// Cover beside a title and buttons, then song rows (album, playlist, station, mix, song).
    Detail,
    /// The same with numbered rows (album).
    Album,
    /// The same with a row of filters above the songs (playlist).
    Playlist,
    /// Round photo beside a name and buttons, the latest release and top songs, then a shelf.
    Artist,
    /// The best match beside songs, then a shelf (search).
    Results,
    /// Filters, wide cards, songs, then a shelf (New).
    Releases,
    /// Song rows only.
    Rows,
    /// Song rows below a heading (charts, history).
    Listed,
    /// A row of filters, then song rows below column names (library songs).
    Songs,
    /// A row of filters, then plain rows (library artists).
    FilteredRows,
    /// A grid of covers only.
    Grid,
    /// A row of filters, then a grid of covers (library albums, playlists).
    FilteredGrid,
    /// The same with folders above the covers (library playlists).
    FolderedGrid,
    /// Wide coloured tiles (moods, genres).
    Tiles,
    /// Number tiles, then rows (Replay).
    Numbers,
    /// People cards side by side.
    People,
    /// People cards, then the Friends Mix with its songs (Friends).
    Friends,
}

fn bone(class: &'static str) -> impl IntoView {
    view! { <span class=format!("af-v2-skeleton mu-bone {class}")></span> }
}

fn cover_bones(count: usize, class: &'static str) -> impl IntoView {
    let cards = (0..count)
        .map(|_| {
            view! {
                <div class="mu-bone-card">
                    {bone("mu-bone--cover")}
                    {bone("mu-bone--line")}
                    {bone("mu-bone--line mu-bone--short")}
                </div>
            }
        })
        .collect_view();
    view! { <div class=class>{cards}</div> }
}

fn row_bones(count: usize, numbered: bool) -> impl IntoView {
    let rows = (0..count)
        .map(|_| {
            view! {
                <div class="mu-bone-row">
                    {bone("mu-bone--thumb")}
                    <div class="mu-bone-copy">
                        {bone("mu-bone--line")}
                        {bone("mu-bone--line mu-bone--short")}
                    </div>
                    {bone("mu-bone--time")}
                </div>
            }
        })
        .collect_view();
    let class = if numbered {
        "mu-bone-rows mu-bone-rows--numbered"
    } else {
        "mu-bone-rows"
    };
    view! { <div class=class>{rows}</div> }
}

/// The row of filters above a list. A `wide` one is folded away on phones.
fn bar_bones(wide: bool) -> impl IntoView {
    let class = if wide {
        "mu-bone-bar mu-bone-bar--wide"
    } else {
        "mu-bone-bar"
    };
    view! { <div class=class>{bone("mu-bone--field")} {bone("mu-bone--pick")}</div> }
}

fn listed_bones(count: usize) -> impl IntoView {
    view! {
        <div class="mu-bone-section">
            {bone("mu-bone--heading")}
            {row_bones(count, false)}
        </div>
    }
}

fn shelf_bones() -> impl IntoView {
    view! {
        <div class="mu-bone-section">
            {bone("mu-bone--heading")}
            {cover_bones(8, "mu-shelf-rail mu-bone-shelf")}
        </div>
    }
}

/// Loading shapes in the layout of the page that follows.
#[component]
pub fn MusicLoading(kind: MusicLoadingKind) -> impl IntoView {
    let shapes = match kind {
        MusicLoadingKind::Shelves => {
            view! { {shelf_bones()} {shelf_bones()} {shelf_bones()} }.into_any()
        }
        MusicLoadingKind::Detail
        | MusicLoadingKind::Album
        | MusicLoadingKind::Playlist
        | MusicLoadingKind::Artist => {
            let artist = kind == MusicLoadingKind::Artist;
            view! {
                <div class="mu-bone-hero">
                    {bone(if artist { "mu-bone--hero mu-bone--round" } else { "mu-bone--hero" })}
                    <div class="mu-bone-copy">
                        {bone("mu-bone--title")}
                        {(kind == MusicLoadingKind::Album).then(|| bone("mu-bone--byline"))}
                        {bone("mu-bone--line mu-bone--short")}
                        {(kind == MusicLoadingKind::Album).then(|| view! {
                            {bone("mu-bone--line mu-bone--about")} {bone("mu-bone--line mu-bone--about")}
                        })}
                        <div class="mu-bone-buttons">
                            {bone("mu-bone--button")} {bone("mu-bone--button")}
                            {bone("mu-bone--button mu-bone--third")}
                            {bone("mu-bone--button mu-bone--dot")}
                            {bone("mu-bone--button mu-bone--dot")}
                        </div>
                    </div>
                </div>
                {match kind {
                    MusicLoadingKind::Artist => view! {
                        <div class="mu-br-artist-spotlight">
                            <div class="mu-bone-section">
                                {bone("mu-bone--heading")}
                                <div class="mu-bone-release">
                                    {bone("mu-bone--release")}
                                    <div class="mu-bone-copy">
                                        {bone("mu-bone--line")}
                                        {bone("mu-bone--line mu-bone--short")}
                                    </div>
                                </div>
                            </div>
                            {listed_bones(4)}
                        </div>
                        {shelf_bones()}
                    }
                    .into_any(),
                    MusicLoadingKind::Playlist => view! {
                        <div class="mu-bone-block">{bar_bones(false)} {row_bones(8, false)}</div>
                    }
                    .into_any(),
                    _ => row_bones(8, kind == MusicLoadingKind::Album).into_any(),
                }}
            }
            .into_any()
        }
        MusicLoadingKind::Results => view! {
            <div class="mu-br-top-stage">
                <div class="mu-bone-section">
                    {bone("mu-bone--heading")}
                    {bone("mu-bone--best")}
                </div>
                {listed_bones(4)}
            </div>
            {shelf_bones()}
        }
        .into_any(),
        MusicLoadingKind::Releases => {
            let chips = (0..4).map(|_| bone("mu-bone--chip")).collect_view();
            let cards = (0..3).map(|_| bone("mu-bone--wide")).collect_view();
            view! {
                <div class="mu-bone-block mu-bone-releases">
                    <div class="mu-bone-bar">{chips}</div>
                    <div class="mu-bone-section">
                        {bone("mu-bone--heading")}
                        <div class="mu-br-hero-rail mu-bone-shelf">{cards}</div>
                    </div>
                </div>
                {listed_bones(4)}
                {shelf_bones()}
            }
            .into_any()
        }
        MusicLoadingKind::Rows => row_bones(10, false).into_any(),
        MusicLoadingKind::Listed => listed_bones(10).into_any(),
        MusicLoadingKind::Songs => view! {
            <div class="mu-bone-block mu-bone-songs">
                <div class="mu-bone-bar">
                    {bone("mu-bone--field")} {bone("mu-bone--pick")}
                    {bone("mu-bone--pick mu-bone--third")}
                </div>
                <div class="mu-bone-list-head">{bone("mu-bone--line")}</div>
                {row_bones(10, false)}
            </div>
        }
        .into_any(),
        MusicLoadingKind::FilteredRows => view! {
            <div class="mu-bone-block">{bar_bones(true)} {row_bones(10, false)}</div>
        }
        .into_any(),
        MusicLoadingKind::Grid => cover_bones(12, "mu-shelf-grid").into_any(),
        MusicLoadingKind::FilteredGrid => view! {
            <div class="mu-bone-block">{bar_bones(true)} {cover_bones(12, "mu-shelf-grid")}</div>
        }
        .into_any(),
        MusicLoadingKind::FolderedGrid => view! {
            <div class="mu-bone-block">
                {bar_bones(true)}
                <div class="mu-bone-section">
                    {bone("mu-bone--heading")}
                    <div class="mu-fld-grid">{bone("mu-bone--folder")}</div>
                </div>
                <div class="mu-bone-section">
                    {bone("mu-bone--heading")} {cover_bones(6, "mu-shelf-grid")}
                </div>
            </div>
        }
        .into_any(),
        MusicLoadingKind::Tiles => {
            let tiles = (0..10).map(|_| bone("mu-bone--tile")).collect_view();
            view! { <div class="mu-br-category-grid">{tiles}</div> }.into_any()
        }
        MusicLoadingKind::Numbers => {
            let tiles = (0..4).map(|_| bone("mu-bone--number")).collect_view();
            view! {
                <div class="mu-bone-block">
                    {bar_bones(false)} <div class="mu-p-kpi-grid">{tiles}</div>
                </div>
                {listed_bones(6)}
            }
            .into_any()
        }
        MusicLoadingKind::People | MusicLoadingKind::Friends => {
            let people = (0..4)
                .map(|_| {
                    view! {
                        <div class="mu-friend-card">
                            <div class="mu-friend-card-head">
                                {bone("mu-bone--face")} {bone("mu-bone--line mu-bone--short")}
                            </div>
                            {row_bones(1, false)}
                        </div>
                    }
                })
                .collect_view();
            let mix = (kind == MusicLoadingKind::Friends).then(|| {
                view! {
                    <div class="mu-mix-head">
                        <span class="mu-art">{bone("mu-bone--cover")}</span>
                        <div class="mu-detail-meta">
                            {bone("mu-bone--heading")} {bone("mu-bone--line")}
                            {bone("mu-bone--button")}
                        </div>
                    </div>
                    {row_bones(6, false)}
                }
            });
            view! { <div class="mu-friend-grid">{people}</div> {mix} }.into_any()
        }
    };
    view! {
        <div class="mu-bones" role="status" aria-busy="true" aria-label="Loading">
            {shapes}
        </div>
    }
}

/// The one way Music says that something could not be loaded. `what` completes
/// "Could not load …" ("your songs", "this playlist", "listening activity").
#[component]
pub fn MusicLoadFailed(
    #[prop(into)] what: String,
    #[prop(optional, into)] message: Option<String>,
    #[prop(optional, into)] on_retry: Option<Callback<()>>,
) -> impl IntoView {
    view! {
        <div class="mu-notice" role="alert">
            <span class="af-v2-empty-icon"><Icon name=IconName::CircleAlert class="af-icon--lg" /></span>
            <p class="mu-notice-title">{format!("Could not load {what}")}</p>
            {message
                .filter(|m| !m.trim().is_empty())
                .map(|m| view! { <p class="mu-notice-text">{m}</p> })}
            {on_retry.map(|retry| view! {
                <button type="button" class="af-v2-btn-primary" on:click=move |_| retry.run(())>
                    "Try Again"
                </button>
            })}
        </div>
    }
}

/// The one way Music says that this device is offline.
#[component]
pub fn MusicOffline() -> impl IntoView {
    let app = crate::app();
    view! {
        <div class="mu-notice" role="status">
            <span class="af-v2-empty-icon"><Icon name=IconName::WifiOff class="af-icon--lg" /></span>
            <p class="mu-notice-title">"You're offline"</p>
            <p class="mu-notice-text">
                "Reconnect to see this page. Songs in your queue keep playing if they are already loaded."
            </p>
            <button
                type="button"
                class="af-v2-btn-primary"
                on:click=move |_| {
                    let Some(win) = web_sys::window() else {
                        return;
                    };
                    // The pages listen for this event and load again.
                    if win.navigator().on_line() {
                        if let Ok(ev) = web_sys::Event::new("online") {
                            let _ = win.dispatch_event(&ev);
                        }
                    } else {
                        app.show_toast("warn", "Still offline.");
                    }
                }
            >
                "Try Again"
            </button>
        </div>
    }
}
