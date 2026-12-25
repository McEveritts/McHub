//! Native YouTube workspace: one `<TubePage />` serves every `/youtube*` path.
//!
//! The page derives a [`Memo<TubeView>`] from `AppContext::path`, so sub-navigation (feed →
//! watch → channel → search) never remounts it: only the inner view switches when the view
//! *kind* changes, and every view follows its own parameters reactively. Playback itself lives
//! in the persistent `<TubePlayerHost />`; this page drives it through [`TubeUiContext`].

use gloo_timers::callback::Timeout;
use leptos::ev;
use leptos::prelude::*;
use mchub_models::{
    is_safe_tube_party_code, is_valid_yt_handle, TubeResolveResponse, TubeStatus,
    TubeSuggestionsResponse,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_get, encode_uri_component};
use crate::components::{Callout, EmptyState};
use crate::icons::{Icon, IconName};
use crate::pages::tube_import::ImportReviewView;
use crate::pages::tube_subscriptions::SubscriptionsView;
use crate::pages::tube_views::{
    is_plain_click, load_playlist_queue, ChannelView, FeedView, ForYouView, HistoryView,
    LibraryView, PlaylistView, SearchView, SettingsView, WatchDetails,
};
use crate::tube::player_host::TubeDialog;
use crate::tube::routing::{
    extract_youtube_url_from_text, is_youtube_path, parse_tube_view, tube_channel_href,
    tube_search_href, youtube_url_to_view, TubeView, TUBE_BASE_PATH,
};
use crate::tube::state::{provide_tube_context, set_if_changed, tube_ctx, TubeUiContext};
use crate::AppContext;

const SUGGEST_DEBOUNCE_MS: u32 = 220;
const MAX_SUGGESTIONS: usize = 10;

/// Which sub-view renders; changing parameters inside one kind never rebuilds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TubeViewKind {
    Feed,
    ForYou,
    Subscriptions,
    Watch,
    Search,
    Channel,
    Playlist,
    History,
    Playlists,
    Settings,
    ImportReview,
    Party,
    ShareResolve,
}

impl TubeViewKind {
    pub(crate) fn of(view: &TubeView) -> Self {
        match view {
            TubeView::Feed { .. } => Self::Feed,
            TubeView::ForYou => Self::ForYou,
            TubeView::Subscriptions => Self::Subscriptions,
            TubeView::Watch { .. } => Self::Watch,
            TubeView::Search { .. } => Self::Search,
            TubeView::Channel { .. } => Self::Channel,
            TubeView::Playlist { .. } => Self::Playlist,
            TubeView::History => Self::History,
            TubeView::Playlists => Self::Playlists,
            TubeView::Settings => Self::Settings,
            TubeView::ImportReview => Self::ImportReview,
            TubeView::Party { .. } => Self::Party,
            TubeView::ShareResolve { .. } => Self::ShareResolve,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Feed => "feed",
            Self::ForYou => "for-you",
            Self::Subscriptions => "subscriptions",
            Self::Watch => "watch",
            Self::Search => "search",
            Self::Channel => "channel",
            Self::Playlist => "playlist",
            Self::History => "history",
            Self::Playlists => "playlists",
            Self::Settings => "settings",
            Self::ImportReview => "import",
            Self::Party => "party",
            Self::ShareResolve => "share",
        }
    }
}

/// Whether this account may use the native YouTube frontend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TubeAccess {
    Loading,
    Disabled,
    Denied,
    Ready { demo: bool },
}

pub(crate) fn tube_access(status: Option<&TubeStatus>) -> TubeAccess {
    match status {
        None => TubeAccess::Loading,
        Some(s) if !s.enabled => TubeAccess::Disabled,
        Some(s) if !s.allowed => TubeAccess::Denied,
        Some(s) => TubeAccess::Ready { demo: s.demo_mode },
    }
}

/// `document.title` for a view.
pub(crate) fn tube_page_title(view: &TubeView) -> String {
    match view {
        TubeView::Search { query, .. } if !query.trim().is_empty() => {
            format!("{} · Search · YouTube — McHub", query.trim())
        }
        other => format!("{} · YouTube — McHub", other.title()),
    }
}

/// Where a search-box submission goes: a pasted YouTube link opens directly, `@handle` opens
/// the channel, anything else searches.
pub(crate) fn search_box_target(input: &str, filter: &str) -> Option<String> {
    let q = input.trim();
    if q.is_empty() {
        return None;
    }
    if let Some(url) = extract_youtube_url_from_text(q) {
        return Some(match youtube_url_to_view(&url) {
            Some(view) => view.to_href(),
            None => TubeView::ShareResolve { raw_url: url }.to_href(),
        });
    }
    if q.starts_with('@') && !q.contains(char::is_whitespace) && is_valid_yt_handle(q) {
        return Some(tube_channel_href(q));
    }
    Some(tube_search_href(q, filter))
}

/// Starts whatever the routed view needs from the player (open the video, load the playlist
/// queue, join the party). Runs untracked.
fn drive_view(app: AppContext, tube: TubeUiContext, view: TubeView) {
    match view {
        TubeView::Watch {
            video_id,
            start_secs,
            playlist_id,
            party_code,
            ..
        } => {
            let same = tube.video_id.get_untracked().as_deref() == Some(video_id.as_str());
            let failed = tube.load_state.with_untracked(|s| s.error().is_some());
            let autoplay = !app.nav_is_remote.get_untracked() && (!same || failed);
            tube.open_video(&video_id, start_secs.map(|s| s as f64), autoplay);
            match playlist_id {
                Some(list) => load_playlist_queue(tube, list, video_id),
                None => {
                    let queued = tube
                        .queue
                        .with_untracked(|q| q.position_of(&video_id).is_some());
                    if !queued {
                        set_if_changed(tube.playlist_id, None);
                    }
                }
            }
            if let Some(code) = party_code {
                tube.party_join(&code);
            }
        }
        TubeView::Party { code } => tube.party_join(&code),
        _ => {}
    }
}

#[component]
pub fn TubePage() -> impl IntoView {
    let app = crate::app();
    let tube = tube_ctx().unwrap_or_else(provide_tube_context);

    // Non-YouTube paths (the shell is about to swap pages) keep the last view.
    let view = Memo::new(move |prev: Option<&TubeView>| {
        let path = app.path.get();
        match prev {
            Some(prev) if !is_youtube_path(&path) => prev.clone(),
            _ => parse_tube_view(&path),
        }
    });
    let kind = Memo::new(move |_| view.with(TubeViewKind::of));
    let access = Memo::new(move |_| {
        app.session
            .with(|s| tube_access(s.as_ref().map(|session| &session.tube)))
    });
    let ready = Memo::new(move |_| matches!(access.get(), TubeAccess::Ready { .. }));
    let demo = Memo::new(move |_| matches!(access.get(), TubeAccess::Ready { demo: true }));

    Effect::new(move |_| {
        let music_allowed = app
            .session
            .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed));
        if !music_allowed {
            return;
        }
        let target = view.with(|v| match v {
            TubeView::ShareResolve { raw_url } => music_share_target_href(raw_url, true),
            _ => None,
        });
        if let Some(href) = target {
            untrack(|| app.replace_path(&href));
        }
    });

    Effect::new(move |_| {
        if ready.get() {
            untrack(|| tube.ensure_prefs_loaded());
            tube.warm_up_when_idle();
        }
    });

    Effect::new(move |_| {
        let title = view.with(tube_page_title);
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            doc.set_title(&title);
        }
    });

    Effect::new(move |_| {
        if !ready.get() {
            return;
        }
        let current = view.get();
        tube.open_card_menu.set(None);
        untrack(move || drive_view(app, tube, current));
    });

    let card_menu_outside = window_event_listener(ev::pointerdown, move |ev| {
        if tube.open_card_menu.with_untracked(Option::is_some)
            && !crate::api::event_within(&ev, "[data-tube-card-menu]")
        {
            tube.open_card_menu.set(None);
        }
    });
    let card_menu_escape = window_event_listener(ev::keydown, move |ev| {
        if ev.key() == "Escape" && tube.open_card_menu.with_untracked(Option::is_some) {
            tube.open_card_menu.set(None);
        }
    });
    on_cleanup(move || {
        card_menu_outside.remove();
        card_menu_escape.remove();
    });

    let party_dialog = RwSignal::new(false);

    view! {
        <section
            class="af-page mh-tube-page"
            data-ui="v2"
            data-tube-view=move || kind.get().as_str()
        >
            <HandoffBar tube=tube />
            {move || match access.get() {
                TubeAccess::Loading => {
                    view! {
                        <div class="mh-tube-grid" aria-busy="true" aria-label="Loading YouTube">
                            <div class="mh-tube-thumb af-v2-skeleton"></div>
                            <div class="mh-tube-thumb af-v2-skeleton"></div>
                            <div class="mh-tube-thumb af-v2-skeleton"></div>
                        </div>
                    }
                        .into_any()
                }
                TubeAccess::Disabled => {
                    view! {
                        <EmptyState
                            icon=IconName::TvMinimalPlay
                            title="YouTube is turned off"
                            hint="An admin can turn on the built-in YouTube player from the admin dashboard."
                        />
                    }
                        .into_any()
                }
                TubeAccess::Denied => {
                    view! {
                        <EmptyState
                            icon=IconName::Lock
                            title="YouTube isn't on for your account"
                            hint="Ask an admin to give your account YouTube access."
                        />
                    }
                        .into_any()
                }
                TubeAccess::Ready { .. } => {
                    view! {
                        <Show when=move || kind.get() != TubeViewKind::Watch>
                            <div class="mh-tube-topbar">
                                <TubeSubnav app=app view=view />
                                <div class="mh-tube-topbar-tools">
                                    <TubeSearchBox app=app view=view />
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm mh-tube-join-btn"
                                        data-variant="ghost"
                                        title="Join a watch party with a code"
                                        on:click=move |_| party_dialog.set(true)
                                    >
                                        <Icon name=IconName::Users />
                                        <span>"Join party"</span>
                                    </button>
                                </div>
                            </div>
                        </Show>
                        <Show when=move || demo.get() && kind.get() != TubeViewKind::Watch>
                            <div class="mh-tube-demo-strip" role="note">
                                <span class="af-v2-chip af-v2-chip--xs" data-tone="warn">"Demo mode"</span>
                                <span>"Showing built-in sample YouTube videos and channels."</span>
                            </div>
                        </Show>
                        {move || match kind.get() {
                            TubeViewKind::Feed => view! { <FeedView view=view /> }.into_any(),
                            TubeViewKind::ForYou => view! { <ForYouView /> }.into_any(),
                            TubeViewKind::Subscriptions => view! { <SubscriptionsView /> }.into_any(),
                            TubeViewKind::Watch => view! { <WatchDetails view=view /> }.into_any(),
                            TubeViewKind::Search => view! { <SearchView view=view /> }.into_any(),
                            TubeViewKind::Channel => view! { <ChannelView view=view /> }.into_any(),
                            TubeViewKind::Playlist => {
                                view! { <PlaylistView view=view /> }.into_any()
                            }
                            TubeViewKind::History => view! { <HistoryView /> }.into_any(),
                            TubeViewKind::Playlists => view! { <LibraryView /> }.into_any(),
                            TubeViewKind::Settings => view! { <SettingsView /> }.into_any(),
                            TubeViewKind::ImportReview => {
                                view! { <ImportReviewView /> }.into_any()
                            }
                            TubeViewKind::Party => view! { <PartyJoinView view=view /> }.into_any(),
                            TubeViewKind::ShareResolve => {
                                view! { <ShareResolveView view=view /> }.into_any()
                            }
                        }}
                        <Show when=move || party_dialog.get()>
                            <PartyCodeDialog app=app open=party_dialog />
                        </Show>
                    }
                        .into_any()
                }
            }}
        </section>
    }
}

// ---------------------------------------------------------------------------
// Handoff ("Continue here")
// ---------------------------------------------------------------------------

#[component]
fn HandoffBar(tube: TubeUiContext) -> impl IntoView {
    move || {
        tube.remote_handoff.get().map(|(_, summary, device)| {
            let device = if device.trim().is_empty() {
                "Another device".to_string()
            } else {
                device
            };
            view! {
                <div class="mh-tube-handoff-bar" role="status">
                    <span>
                        <strong>{device}</strong>
                        " · "
                        {summary}
                    </span>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                        on:click=move |_| tube.accept_handoff()
                    >
                        <Icon name=IconName::Play />
                        "Continue here"
                    </button>
                    <button
                        type="button"
                        class="af-v2-icon-btn"
                        aria-label="Dismiss"
                        on:click=move |_| tube.dismiss_handoff()
                    >
                        <Icon name=IconName::X />
                    </button>
                </div>
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Sub-navigation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavSection {
    Feed,
    ForYou,
    Subscriptions,
    History,
    Playlists,
    Settings,
}

fn nav_section(view: &TubeView) -> Option<NavSection> {
    match view {
        TubeView::Feed { .. } => Some(NavSection::Feed),
        TubeView::ForYou => Some(NavSection::ForYou),
        TubeView::Subscriptions | TubeView::ImportReview => Some(NavSection::Subscriptions),
        TubeView::History => Some(NavSection::History),
        TubeView::Playlists | TubeView::Playlist { .. } => Some(NavSection::Playlists),
        TubeView::Settings => Some(NavSection::Settings),
        _ => None,
    }
}

#[component]
fn TubeSubnav(app: AppContext, view: Memo<TubeView>) -> impl IntoView {
    let section = Memo::new(move |_| view.with(nav_section));
    let link = move |target: NavSection,
                     href: String,
                     label: &'static str,
                     ext: Option<&'static str>,
                     icon: IconName| {
        let click_href = href.clone();
        view! {
            <a
                href=href
                aria-current=move || (section.get() == Some(target)).then_some("page")
                on:click=move |ev: web_sys::MouseEvent| {
                    if is_plain_click(&ev) {
                        ev.prevent_default();
                        app.navigate(&click_href);
                    }
                }
            >
                <Icon name=icon />
                <span>
                    {label}
                    {ext.map(|s| view! { <span class="mh-tube-tab-ext">{s}</span> })}
                </span>
            </a>
        }
    };
    view! {
        <nav class="mh-tube-subnav" aria-label="YouTube">
            {link(
                NavSection::Feed,
                TUBE_BASE_PATH.to_string(),
                "Feed",
                None,
                IconName::TvMinimalPlay,
            )}
            {link(
                NavSection::ForYou,
                TubeView::ForYou.to_href(),
                "For you",
                None,
                IconName::Sparkles,
            )}
            {link(
                NavSection::Subscriptions,
                TubeView::Subscriptions.to_href(),
                "Channels",
                None,
                IconName::Layers,
            )}
            {link(
                NavSection::History,
                TubeView::History.to_href(),
                "History",
                None,
                IconName::Clock,
            )}
            {link(
                NavSection::Playlists,
                TubeView::Playlists.to_href(),
                "Playlists",
                None,
                IconName::ListVideo,
            )}
            {link(
                NavSection::Settings,
                TubeView::Settings.to_href(),
                "Settings",
                Some(" & filters"),
                IconName::SlidersHorizontal,
            )}
        </nav>
    }
}

// ---------------------------------------------------------------------------
// Search with debounced autocomplete
// ---------------------------------------------------------------------------

#[component]
fn TubeSearchBox(app: AppContext, view: Memo<TubeView>) -> impl IntoView {
    let text = RwSignal::new(String::new());
    let suggestions = RwSignal::new(Vec::<String>::new());
    let open = RwSignal::new(false);
    let active = RwSignal::new(None::<usize>);
    let seq = StoredValue::new(0u64);
    let timer = StoredValue::new_local(None::<Timeout>);

    // Follow the routed query (and clear stale queries when navigating away from Search).
    Effect::new(move |_| {
        let routed = view.with(|v| match v {
            TubeView::Search { query, .. } => query.clone(),
            _ => String::new(),
        });
        untrack(|| {
            if text.get_untracked() != routed {
                text.set(routed);
            }
        });
    });
    on_cleanup(move || {
        let _ = timer.try_set_value(None);
    });

    let close = move || {
        open.set(false);
        active.set(None);
    };

    let submit = move |raw: String| {
        seq.set_value(seq.get_value().wrapping_add(1));
        timer.set_value(None);
        open.set(false);
        active.set(None);
        let filter = view.with_untracked(|v| match v {
            TubeView::Search { filter, .. } => filter.clone(),
            _ => String::new(),
        });
        if let Some(target) = search_box_target(&raw, &filter) {
            text.set(raw.trim().to_string());
            app.navigate(&target);
        }
    };

    let schedule = move |raw: String| {
        let q = raw.trim().to_string();
        let id = seq.get_value().wrapping_add(1);
        seq.set_value(id);
        if q.chars().count() < 2 || extract_youtube_url_from_text(&q).is_some() {
            timer.set_value(None);
            suggestions.set(Vec::new());
            open.set(false);
            return;
        }
        let handle = Timeout::new(SUGGEST_DEBOUNCE_MS, move || {
            spawn_local(async move {
                let path = format!("/api/hub/tube/suggestions?q={}", encode_uri_component(&q));
                let result = api_get::<TubeSuggestionsResponse>(&path).await;
                if seq.try_get_value() != Some(id) {
                    return;
                }
                if let Ok(resp) = result {
                    let list: Vec<String> = resp
                        .suggestions
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .take(MAX_SUGGESTIONS)
                        .collect();
                    let _ = active.try_set(None);
                    let _ = open.try_set(!list.is_empty());
                    let _ = suggestions.try_set(list);
                }
            });
        });
        timer.set_value(Some(handle));
    };

    let on_keydown = move |ev: web_sys::KeyboardEvent| {
        let count = suggestions.with_untracked(Vec::len);
        let showing = open.get_untracked() && count > 0;
        match ev.key().as_str() {
            "ArrowDown" if showing => {
                ev.prevent_default();
                active.update(|a| *a = Some(a.map_or(0, |i| (i + 1) % count)));
            }
            "ArrowUp" if showing => {
                ev.prevent_default();
                active.update(|a| *a = Some(a.map_or(count - 1, |i| (i + count - 1) % count)));
            }
            "Enter" if showing => {
                let chosen = active
                    .get_untracked()
                    .and_then(|i| suggestions.with_untracked(|s| s.get(i).cloned()));
                if let Some(chosen) = chosen {
                    ev.prevent_default();
                    submit(chosen);
                }
            }
            "Escape" if showing => {
                ev.prevent_default();
                ev.stop_propagation();
                close();
            }
            _ => {}
        }
    };

    view! {
        <form
            class="mh-tube-search-row"
            role="search"
            on:submit=move |ev: web_sys::SubmitEvent| {
                ev.prevent_default();
                submit(text.get_untracked());
            }
        >
            <label class="af-sr-only" for="mh-tube-search-input">
                "Search YouTube"
            </label>
            <div class="af-v2-search mh-tube-search-field">
                <Icon name=IconName::Search class="af-icon--sm mh-tube-search-icon" />
                <input
                    id="mh-tube-search-input"
                    class="af-v2-input"
                    type="search"
                    placeholder="Search YouTube or paste a link"
                    autocomplete="off"
                    enterkeyhint="search"
                    maxlength="300"
                    role="combobox"
                    aria-autocomplete="list"
                    aria-controls="mh-tube-search-suggestions"
                    aria-expanded=move || open.get().to_string()
                    aria-activedescendant=move || {
                        active.get().map(|i| format!("mh-tube-suggestion-{i}"))
                    }
                    prop:value=move || text.get()
                    on:input=move |ev| {
                        let value = event_target_value(&ev);
                        text.set(value.clone());
                        schedule(value);
                    }
                    on:keydown=on_keydown
                    on:focusout=move |_| close()
                />
                <Show when=move || !text.with(|s| s.is_empty())>
                    <button
                        type="button"
                        class="af-v2-icon-btn mh-tube-search-clear"
                        aria-label="Clear search"
                        on:click=move |_| {
                            text.set(String::new());
                            suggestions.set(Vec::new());
                            close();
                        }
                    >
                        <Icon name=IconName::X class="af-icon--sm" />
                    </button>
                </Show>
            </div>
            <Show when=move || open.get() && !suggestions.with(Vec::is_empty)>
                <ul
                    id="mh-tube-search-suggestions"
                    class="mh-tube-suggestions"
                    role="listbox"
                    aria-label="Search suggestions"
                >
                    {move || {
                        suggestions
                            .get()
                            .into_iter()
                            .enumerate()
                            .map(|(i, s)| {
                                let pick = s.clone();
                                view! {
                                    <li
                                        id=format!("mh-tube-suggestion-{i}")
                                        role="option"
                                        aria-selected=move || (active.get() == Some(i)).to_string()
                                        on:pointerdown=|ev| ev.prevent_default()
                                        on:click=move |_| submit(pick.clone())
                                    >
                                        <Icon name=IconName::Search />
                                        <span>{s}</span>
                                    </li>
                                }
                            })
                            .collect_view()
                    }}
                </ul>
            </Show>
        </form>
    }
}

// ---------------------------------------------------------------------------
// Watch party join
// ---------------------------------------------------------------------------

#[component]
fn PartyCodeDialog(app: AppContext, open: RwSignal<bool>) -> impl IntoView {
    let code = RwSignal::new(String::new());
    let error = RwSignal::new(None::<&'static str>);
    let on_close = Callback::new(move |_| open.set(false));
    let join = move || {
        let value = code.get_untracked().trim().to_ascii_uppercase();
        if !is_safe_tube_party_code(&value) {
            error.set(Some("Party codes are 6 letters or digits."));
            return;
        }
        open.set(false);
        app.navigate(&TubeView::Party { code: value }.to_href());
    };
    view! {
        <TubeDialog title="Join a watch party" title_id="mh-tube-party-join-title" on_close=on_close>
            <form
                class="mh-drawer-form"
                on:submit=move |ev: web_sys::SubmitEvent| {
                    ev.prevent_default();
                    join();
                }
            >
                <div class="mh-dialog-body">
                <label class="af-v2-field">
                    <span class="af-v2-label">"Party code"</span>
                    <input
                        class="af-v2-input"
                        type="text"
                        inputmode="text"
                        autocomplete="off"
                        autocapitalize="characters"
                        spellcheck="false"
                        maxlength="6"
                        placeholder="ABC123"
                        prop:value=move || code.get()
                        on:input=move |ev| {
                            code.set(event_target_value(&ev).to_ascii_uppercase());
                            error.set(None);
                        }
                    />
                    <span class="af-v2-hint">
                        {move || error.get().unwrap_or("Ask the host for the code on their screen.")}
                    </span>
                </label>
                </div>
                <div class="mh-dialog-foot">
                    <button type="button" class="af-v2-btn af-v2-btn--sm" on:click=move |_| open.set(false)>
                        "Cancel"
                    </button>
                    <button type="submit" class="af-v2-btn af-v2-btn--sm af-v2-btn-primary">
                        <Icon name=IconName::Users />
                        "Join"
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

/// `/youtube/party/{code}`: joins, then moves to the room's watch page.
#[component]
fn PartyJoinView(view: Memo<TubeView>) -> impl IntoView {
    let app = crate::app();
    let tube = tube_ctx().unwrap_or_else(provide_tube_context);
    let code = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::Party { code } => code.trim().to_ascii_uppercase(),
            _ => String::new(),
        })
    });
    let saw_busy = RwSignal::new(false);
    Effect::new(move |_| {
        if tube.party_busy.get() {
            saw_busy.set(true);
        }
    });
    Effect::new(move |_| {
        let wanted = code.get();
        let target = tube.party.with(|p| {
            p.as_ref()
                .filter(|r| r.code.eq_ignore_ascii_case(&wanted) && !r.video_id.is_empty())
                .map(|r| (r.video_id.clone(), r.code.clone()))
        });
        if let Some((video_id, code)) = target {
            let href = TubeView::Watch {
                video_id,
                start_secs: None,
                playlist_id: None,
                party_code: Some(code),
                is_short: false,
            }
            .to_href();
            untrack(|| app.replace_path(&href));
        }
    });
    let valid = move || is_safe_tube_party_code(&code.get());
    let failed =
        move || saw_busy.get() && !tube.party_busy.get() && tube.party.with(Option::is_none);
    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"Watch party"</h1>
                <p class="af-v2-lede">{move || format!("Party code {}", code.get())}</p>
            </div>
        </header>
        {move || {
            if !valid() {
                view! {
                    <Callout
                        tone="bad"
                        title="That party code doesn't look right"
                        body="Party codes are 6 letters or digits."
                    />
                }
                    .into_any()
            } else if failed() {
                view! {
                    <Callout tone="bad" title="Couldn't join this party">
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            on:click=move |_| tube.party_join(&code.get_untracked())
                        >
                            <Icon name=IconName::RefreshCw />
                            "Try again"
                        </button>
                    </Callout>
                }
                    .into_any()
            } else {
                view! {
                    <p class="af-v2-hint" role="status" aria-live="polite">
                        "Joining the watch party…"
                    </p>
                }
                    .into_any()
            }
        }}
    }
}

/// Redirects shared `music.youtube.com` links into Music (`/music/search?q=<link>`) when Music is on.
pub(crate) fn music_share_target_href(raw: &str, music_allowed: bool) -> Option<String> {
    if !music_allowed {
        return None;
    }
    let url = extract_youtube_url_from_text(raw)?;
    let lower = url.to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))?;
    let host = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if host == "music.youtube.com" {
        Some(format!("/music/search?q={}", encode_uri_component(&url)))
    } else {
        None
    }
}

/// `/youtube?share_url=` (Android share target and pasted links): resolve to a McHub view.
#[component]
fn ShareResolveView(view: Memo<TubeView>) -> impl IntoView {
    let app = crate::app();
    let raw = Memo::new(move |_| {
        view.with(|v| match v {
            TubeView::ShareResolve { raw_url } => raw_url.clone(),
            _ => String::new(),
        })
    });
    let error = RwSignal::new(None::<String>);
    Effect::new(move |_| {
        let raw_url = raw.get();
        if raw_url.trim().is_empty() {
            return;
        }
        untrack(|| error.set(None));
        let music_allowed = app
            .session
            .with(|s| s.as_ref().is_some_and(|sess| sess.music.allowed));
        if let Some(music_href) = music_share_target_href(&raw_url, music_allowed) {
            untrack(|| app.replace_path(&music_href));
            return;
        }
        let local = extract_youtube_url_from_text(&raw_url)
            .and_then(|u| youtube_url_to_view(&u))
            .filter(|v| !matches!(v, TubeView::ShareResolve { .. }));
        if let Some(target) = local {
            untrack(|| app.replace_path(&target.to_href()));
            return;
        }
        let url = extract_youtube_url_from_text(&raw_url).unwrap_or_else(|| raw_url.clone());
        spawn_local(async move {
            let path = format!("/api/hub/tube/resolve?url={}", encode_uri_component(&url));
            let result = api_get::<TubeResolveResponse>(&path).await;
            if raw.try_get_untracked().as_deref() != Some(raw_url.as_str()) {
                return;
            }
            match result {
                Ok(resp)
                    if is_youtube_path(&resp.target_path)
                        && !matches!(
                            parse_tube_view(&resp.target_path),
                            TubeView::ShareResolve { .. }
                        ) =>
                {
                    app.replace_path(&resp.target_path);
                }
                Ok(_) => {
                    let _ = error.try_set(Some(
                        "That link doesn't point to a YouTube video, channel or playlist."
                            .to_string(),
                    ));
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    });
    view! {
        <header class="af-v2-page-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"Opening link"</h1>
                <p class="af-v2-lede">{move || raw.get()}</p>
            </div>
        </header>
        {move || match error.get() {
            Some(message) => {
                view! { <Callout tone="bad" title="Couldn't open this link" body=message /> }
                    .into_any()
            }
            None => {
                view! {
                    <p class="af-v2-hint" role="status" aria-live="polite">
                        "Finding it on YouTube…"
                    </p>
                }
                    .into_any()
            }
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(enabled: bool, allowed: bool, demo: bool) -> TubeStatus {
        TubeStatus {
            enabled,
            allowed,
            demo_mode: demo,
            max_height: 1080,
        }
    }

    #[test]
    fn access_gate_follows_session_status() {
        assert_eq!(tube_access(None), TubeAccess::Loading);
        assert_eq!(
            tube_access(Some(&status(false, true, false))),
            TubeAccess::Disabled
        );
        assert_eq!(
            tube_access(Some(&status(true, false, false))),
            TubeAccess::Denied
        );
        assert_eq!(
            tube_access(Some(&status(true, true, true))),
            TubeAccess::Ready { demo: true }
        );
    }

    #[test]
    fn view_kinds_ignore_parameters() {
        let a = parse_tube_view("/youtube/watch?v=dQw4w9WgXcQ");
        let b = parse_tube_view("/youtube/watch?v=9bZkp7q19f0&t=30");
        assert_eq!(TubeViewKind::of(&a), TubeViewKind::Watch);
        assert_eq!(TubeViewKind::of(&a), TubeViewKind::of(&b));
        assert_eq!(
            TubeViewKind::of(&parse_tube_view("/youtube/search?q=rust")),
            TubeViewKind::Search
        );
        assert_eq!(
            TubeViewKind::of(&parse_tube_view("/youtube/settings")),
            TubeViewKind::Settings
        );
        assert_eq!(
            TubeViewKind::of(&parse_tube_view("/youtube/channels")),
            TubeViewKind::Subscriptions
        );
        assert_eq!(
            TubeViewKind::of(&parse_tube_view("/feed/channels")),
            TubeViewKind::Subscriptions
        );
    }

    #[test]
    fn page_titles_include_the_query() {
        assert_eq!(
            tube_page_title(&TubeView::Search {
                query: "lofi".into(),
                filter: String::new()
            }),
            "lofi · Search · YouTube — McHub"
        );
        assert_eq!(
            tube_page_title(&TubeView::History),
            "History · YouTube — McHub"
        );
        assert_eq!(
            tube_page_title(&TubeView::Subscriptions),
            "Channels · YouTube — McHub"
        );
    }

    #[test]
    fn search_box_routes_links_handles_and_queries() {
        assert_eq!(search_box_target("   ", ""), None);
        let watch = search_box_target("look https://youtu.be/dQw4w9WgXcQ", "").unwrap();
        assert!(watch.starts_with("/youtube/watch?v=dQw4w9WgXcQ"), "{watch}");
        assert_eq!(
            search_box_target("@veritasium", "").as_deref(),
            Some("/youtube/channel/@veritasium")
        );
        assert_eq!(
            search_box_target("rust lang", "videos").as_deref(),
            Some(tube_search_href("rust lang", "videos").as_str())
        );
    }

    #[test]
    fn sub_nav_marks_the_active_section() {
        assert!(nav_section(&TubeView::History) == Some(NavSection::History));
        assert!(nav_section(&TubeView::ForYou) == Some(NavSection::ForYou));
        assert!(nav_section(&TubeView::Subscriptions) == Some(NavSection::Subscriptions));
        assert!(
            nav_section(&TubeView::Playlist {
                playlist_id: "PL123".into()
            }) == Some(NavSection::Playlists)
        );
        assert!(nav_section(&parse_tube_view("/youtube/watch?v=dQw4w9WgXcQ")).is_none());
    }

    #[test]
    fn music_share_target_routes_ytm_links_only_when_music_allowed() {
        let ytm = "https://music.youtube.com/watch?v=mcdSynth001";
        assert_eq!(
            music_share_target_href(ytm, true).as_deref(),
            Some("/music/search?q=https%3A%2F%2Fmusic.youtube.com%2Fwatch%3Fv%3DmcdSynth001")
        );
        assert_eq!(
            music_share_target_href(
                "Check out https://music.youtube.com/playlist?list=OLAK5uy_abc",
                true
            )
            .as_deref(),
            Some("/music/search?q=https%3A%2F%2Fmusic.youtube.com%2Fplaylist%3Flist%3DOLAK5uy_abc")
        );
        assert_eq!(music_share_target_href(ytm, false), None);
        assert_eq!(
            music_share_target_href("https://www.youtube.com/watch?v=dQw4w9WgXcQ", true),
            None
        );
    }
}
