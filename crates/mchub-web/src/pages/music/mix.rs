//! `/music/mix/{slug}` Personalized mix detail page, playback helpers, and state logic.

use std::sync::Arc;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    music_chat_media_id, MediaKind, MediaRef, MusicPlaylistPage, MusicPlaylistSummary, MusicTrack,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{encode_uri_component, get_json_cancellable, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::music::components::{MusicArtwork, MusicBackLink, MusicEmptyState, TrackRow};
use crate::music::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind};
use crate::pages::music::for_you::{
    classify_api_error, is_menu_blocking_refresh, MixCover, PersonalError, PersonalErrorBanner,
};
use crate::pages::music::home::browse::{is_source_current, play_pause_label, DetailHead};
use crate::pages::tube_views::go;

/// Builds the API URL for a personalized mix detail page.
pub fn build_mix_url(slug: &str) -> String {
    format!("/api/hub/music/mixes/{}", encode_uri_component(slug.trim()))
}

/// Lifecycle state for `/music/mix/{slug}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MixState {
    #[default]
    Loading,
    Ready(MusicPlaylistPage),
    /// Mood mix pool is being fetched in the background; fills in quietly once ready.
    WarmingUp(MusicPlaylistSummary),
    /// Server returned a valid mix definition with zero eligible tracks yet (cold start / all hidden).
    Empty(MusicPlaylistSummary),
    Error(PersonalError),
}

/// True when the server indicated this mix's shared mood pool is currently being prepared
/// in the background ("Getting this mix ready").
pub fn is_mix_warming_up(page: &MusicPlaylistPage) -> bool {
    page.items.is_empty()
        && page
            .playlist
            .description
            .trim()
            .starts_with("Getting this mix ready")
}

/// Classifies a fetched [`MusicPlaylistPage`] into `Ready`, `WarmingUp`, or `Empty`.
pub fn evaluate_mix_state(page: MusicPlaylistPage) -> MixState {
    if !page.items.is_empty() {
        MixState::Ready(page)
    } else if is_mix_warming_up(&page) {
        MixState::WarmingUp(page.playlist)
    } else {
        MixState::Empty(page.playlist)
    }
}

/// Bounded fallback re-check delays (ms) while a mix is in `WarmingUp` (in case WS is reconnecting).
pub const MIX_WARMING_FALLBACK_DELAYS_MS: [u32; 4] = [4_000, 9_000, 16_000, 25_000];

/// Extracts playable tracks from a mix page, preserving order and skipping unavailable rows.
pub fn playable_mix_tracks(page: &MusicPlaylistPage) -> Vec<MusicTrack> {
    page.items
        .iter()
        .map(|item| &item.track)
        .filter(|t| !t.state.unavailable)
        .cloned()
        .collect()
}

/// Maps a clicked row index in `page.items` to its index inside `playable_mix_tracks(page)`.
/// Returns `None` if the clicked track itself is unavailable or out of range.
pub fn playable_start_index(page: &MusicPlaylistPage, row_index: usize) -> Option<usize> {
    let clicked = page.items.get(row_index)?;
    if clicked.track.state.unavailable {
        return None;
    }
    let idx = page.items[..row_index]
        .iter()
        .filter(|item| !item.track.state.unavailable)
        .count();
    Some(idx)
}

/// Human-readable mix summary line (`"25 songs, 1 hr 24 min"` or `"0 songs"`).
pub fn format_mix_meta(track_count: u32, duration_ms: Option<u64>) -> String {
    let songs = if track_count == 1 {
        "1 song".to_string()
    } else {
        format!("{track_count} songs")
    };
    let mins = duration_ms.unwrap_or(0) / 60_000;
    if mins == 0 {
        return songs;
    }
    if mins < 60 {
        format!("{songs}, {mins} min")
    } else {
        let hrs = mins / 60;
        let rem = mins % 60;
        if rem == 0 {
            format!("{songs}, {hrs} hr")
        } else {
            format!("{songs}, {hrs} hr {rem} min")
        }
    }
}

/// Reactive data loader and playback controller for `/music/mix/{slug}`.
#[derive(Clone, Copy)]
pub struct MixController {
    pub state: RwSignal<MixState>,
    warm_poll_seq: RwSignal<u32>,
    canceler: StoredValue<RequestCanceler, LocalStorage>,
}

impl MixController {
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(MixState::Loading),
            warm_poll_seq: RwSignal::new(0),
            canceler: StoredValue::new_local(RequestCanceler::new()),
        }
    }

    pub fn load(&self, slug: String) {
        self.load_inner(slug, false);
    }

    /// Quietly refreshes the mix without showing a loading skeleton/spinner.
    pub fn load_silent(&self, slug: String) {
        self.load_inner(slug, true);
    }

    fn load_inner(&self, slug: String, silent: bool) {
        if !silent {
            self.state.set(MixState::Loading);
        }
        let Some(canceler) = self.canceler.try_get_value() else {
            return;
        };
        let url = build_mix_url(&slug);
        let this = *self;
        let slug_for_warm = slug;
        spawn_local(async move {
            let outcome = get_json_cancellable::<MusicPlaylistPage>(&url, &canceler).await;
            let Some(res) = outcome else {
                return;
            };
            match res {
                Ok(page) => {
                    let next = evaluate_mix_state(page);
                    let is_warming = matches!(next, MixState::WarmingUp(_));
                    let _ = this.state.try_set(next);
                    if is_warming && !silent {
                        this.schedule_warming_fallback(slug_for_warm);
                    }
                }
                Err(err) => {
                    if !silent {
                        let _ = this
                            .state
                            .try_set(MixState::Error(classify_api_error(&err)));
                    }
                }
            }
        });
    }

    fn schedule_warming_fallback(&self, slug: String) {
        let seq = self.warm_poll_seq.get_untracked().wrapping_add(1);
        self.warm_poll_seq.set(seq);
        let this = *self;
        spawn_local(async move {
            for delay_ms in MIX_WARMING_FALLBACK_DELAYS_MS {
                TimeoutFuture::new(delay_ms).await;
                if this.warm_poll_seq.try_get_untracked() != Some(seq) {
                    return;
                }
                let still_warming = this
                    .state
                    .try_with_untracked(|s| matches!(s, MixState::WarmingUp(_)))
                    .unwrap_or(false);
                if !still_warming {
                    return;
                }
                this.load_silent(slug.clone());
            }
        });
    }

    pub fn play_all(&self, slug: &str) {
        let Some(music) = music_ctx() else { return };
        let tracks = self.state.with_untracked(|s| match s {
            MixState::Ready(page) => playable_mix_tracks(page),
            _ => Vec::new(),
        });
        if !tracks.is_empty() {
            music.play_now(tracks, 0, format!("mix:{slug}"));
        }
    }

    pub fn shuffle_all(&self, slug: &str) {
        let Some(music) = music_ctx() else { return };
        let tracks = self.state.with_untracked(|s| match s {
            MixState::Ready(page) => playable_mix_tracks(page),
            _ => Vec::new(),
        });
        if !tracks.is_empty() {
            music.shuffle_play(tracks, format!("mix:{slug}"));
        }
    }

    pub fn play_from_row(&self, slug: &str, row_index: usize) {
        let Some(music) = music_ctx() else { return };
        let payload = self.state.with_untracked(|s| match s {
            MixState::Ready(page) => {
                let start = playable_start_index(page, row_index)?;
                Some((playable_mix_tracks(page), start))
            }
            _ => None,
        });
        if let Some((tracks, start)) = payload {
            music.play_now(tracks, start, format!("mix:{slug}"));
        }
    }

    pub fn abort(&self) {
        let _ = self.warm_poll_seq.try_update(|s| *s = s.wrapping_add(1));
        if let Some(canceler) = self.canceler.try_get_value() {
            canceler.abort();
        }
    }
}

impl Default for MixController {
    fn default() -> Self {
        Self::new()
    }
}

fn mix_cover(slug: String, summary: &MusicPlaylistSummary) -> AnyView {
    let art = summary
        .art
        .clone()
        .or_else(|| summary.cover_arts.first().cloned());
    // Its name stands beside it in large letters, so the picture has the whole cover.
    match art {
        Some(art) => view! {
            <MusicArtwork art=Some(art) alt=summary.title.clone() size=240 />
        }
        .into_any(),
        None => view! { <MixCover slug=slug title=summary.title.clone() art=None /> }.into_any(),
    }
}

/// Top of a mix that has no songs yet.
fn empty_mix_head(slug: String, summary: MusicPlaylistSummary) -> impl IntoView {
    view! {
        <DetailHead cover=mix_cover(slug, &summary) title=summary.title class="mu-p-mix-head" />
    }
}

#[component]
pub fn MusicMixPage(slug: String) -> impl IntoView {
    let app = crate::app();
    let mix_music = music_ctx();
    let controller = MixController::new();
    let slug_sv = StoredValue::new(slug);

    Effect::new(move |_| {
        controller.load(slug_sv.get_value());
    });

    // When the background mood or personal task finishes and bumps `library_revision`,
    // fill in a warming-up mix immediately (or quietly refresh when no menu is open).
    let last_lib_rev = StoredValue::new(
        mix_music
            .map(|m| m.library_revision.get_untracked())
            .unwrap_or(0),
    );
    let pending_refresh = RwSignal::new(false);
    Effect::new(move |_| {
        let Some(m) = mix_music else {
            return;
        };
        let rev = m.library_revision.get();
        let prev = last_lib_rev.get_value();
        if rev > prev {
            last_lib_rev.set_value(rev);
            let menu_open = is_menu_blocking_refresh(
                m.open_track_menu.with_untracked(|v| v.is_some()),
                m.add_to_playlist.with_untracked(|v| v.is_some()),
            );
            if menu_open {
                pending_refresh.set(true);
            } else {
                pending_refresh.set(false);
                controller.load_silent(slug_sv.get_value());
            }
        }
    });
    Effect::new(move |_| {
        let Some(m) = mix_music else {
            return;
        };
        let menu_open = is_menu_blocking_refresh(
            m.open_track_menu.with(|v| v.is_some()),
            m.add_to_playlist.with(|v| v.is_some()),
        );
        if !menu_open && pending_refresh.get_untracked() {
            pending_refresh.set(false);
            controller.load_silent(slug_sv.get_value());
        }
    });

    on_cleanup(move || controller.abort());

    let is_current = Memo::new(move |_| {
        slug_sv.with_value(|slug| is_source_current(mix_music, &format!("mix:{slug}")))
    });
    let is_playing =
        Memo::new(move |_| is_current.get() && mix_music.is_some_and(|m| m.playing.get()));
    let play_or_pause = move |_| match mix_music {
        Some(m) if is_current.get_untracked() => m.toggle(),
        _ => slug_sv.with_value(|slug| controller.play_all(slug)),
    };

    view! {
        <section class="mu-section mu-p-mix-page">
            <MusicBackLink fallback_href="/music" label="Listen Now" />
            {move || match controller.state.get() {
                MixState::Loading => view! {
                    <MusicLoading kind=MusicLoadingKind::Detail />
                }.into_any(),
                MixState::WarmingUp(summary) => view! {
                    {empty_mix_head(slug_sv.get_value(), summary)}
                    <MusicEmptyState
                        icon=IconName::Sparkles
                        title="Getting this mix ready"
                        hint="The songs show up here by themselves in a moment."
                    />
                }.into_any(),
                MixState::Empty(summary) => {
                    let hint = if summary.id == "mix:friends" {
                        "Songs show up here once your friends share what they listen to."
                    } else {
                        "Play or favorite a few songs and this mix fills up."
                    };
                    view! {
                        {empty_mix_head(slug_sv.get_value(), summary)}
                        <MusicEmptyState
                            icon=IconName::Sparkles
                            title="No songs in this mix yet"
                            hint=hint
                        >
                            <a
                                href="/music/new"
                                class="af-v2-btn"
                                on:click=go(app, "/music/new".to_string())
                            >
                                "See what's new"
                            </a>
                        </MusicEmptyState>
                    }.into_any()
                }
                MixState::Error(err) => view! {
                    <PersonalErrorBanner
                        err=err
                        what="this mix"
                        on_retry=Callback::new(move |()| controller.load(slug_sv.get_value()))
                    />
                }.into_any(),
                MixState::Ready(page) => {
                    let pl = page.playlist.clone();
                    let meta = format_mix_meta(pl.track_count, pl.duration_ms);
                    let playable = playable_mix_tracks(&page);
                    let has_playable = !playable.is_empty();
                    let playable_add_pl = playable.clone();
                    let playable = Arc::new(playable);
                    let share_title = pl.title.clone();
                    let share_sub = meta.clone();
                    let share_slug = slug_sv.get_value();
                    let queue_src = format!("mix:{share_slug}");
                    let pl_id = pl.id.clone();

                    // Pre-compute queue start index per row so clicking any playable row starts
                    // cleanly on that exact song even if earlier rows are unavailable.
                    let row_entries: Vec<(usize, mchub_models::MusicPlaylistItem, usize)> = page
                        .items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| {
                            let start = playable_start_index(&page, i).unwrap_or(0);
                            (i, item.clone(), start)
                        })
                        .collect();

                    view! {
                        <>
                            <DetailHead
                                cover=mix_cover(share_slug.clone(), &pl)
                                title=pl.title
                                facts=meta
                                about=pl.description
                                class="mu-p-mix-head"
                            >
                                        <button
                                            type="button"
                                            class="af-v2-btn-primary"
                                            disabled=!has_playable
                                            on:click=play_or_pause
                                        >
                                            {play_pause_label(is_playing)}
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            disabled=!has_playable
                                            on:click=move |_| slug_sv.with_value(|s| controller.shuffle_all(s))
                                        >
                                            <Icon name=IconName::Shuffle class="af-icon--sm" />
                                            <span>"Shuffle"</span>
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-icon-btn"
                                            data-variant="ghost"
                                            aria-label="Add to Playlist"
                                            title="Add to Playlist"
                                            disabled=!has_playable
                                            on:click=move |_| {
                                                if let Some(m) = mix_music {
                                                    m.open_add_to_playlist(playable_add_pl.clone());
                                                }
                                            }
                                        >
                                            <Icon name=IconName::ListPlus class="af-icon--sm" />
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-icon-btn"
                                            data-variant="ghost"
                                            aria-label="Share to Chat"
                                            title="Share to Chat"
                                            on:click=move |_| {
                                                let media_ref = MediaRef {
                                                    item_id: music_chat_media_id("mix", &share_slug),
                                                    title: share_title.clone(),
                                                    kind: MediaKind::Music,
                                                    subtitle: Some(share_sub.clone()),
                                                    year: None,
                                                    tmdb_id: None,
                                                };
                                                app.open_discuss_with_media_ref_and_body(media_ref, None);
                                            }
                                        >
                                            <Icon name=IconName::Share2 class="af-icon--sm" />
                                        </button>
                            </DetailHead>

                            <div class="mu-track-list">
                                {row_entries
                                    .into_iter()
                                    .map(|(i, item, q_idx)| {
                                        let mk = format!("mix:{pl_id}:{}", item.item_id);
                                        view! {
                                            <TrackRow
                                                track=item.track
                                                index=i as u32 + 1
                                                queue_tracks=playable.clone()
                                                queue_index=q_idx
                                                queue_source=queue_src.clone()
                                                menu_key=mk
                                            />
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        </>
                    }.into_any()
                }
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MusicPlaylistItem, MusicTrackState};

    fn mk_item(id: &str, unavailable: bool) -> MusicPlaylistItem {
        MusicPlaylistItem {
            item_id: format!("item_{id}"),
            track: MusicTrack {
                track_ref: id.to_string(),
                title: format!("Track {id}"),
                state: MusicTrackState {
                    unavailable,
                    ..Default::default()
                },
                ..Default::default()
            },
            added_by: None,
            added_at: None,
        }
    }

    #[test]
    fn build_mix_url_encodes_slug() {
        assert_eq!(build_mix_url("favorites"), "/api/hub/music/mixes/favorites");
        assert_eq!(
            build_mix_url("  heavy_rotation "),
            "/api/hub/music/mixes/heavy_rotation"
        );
        assert_eq!(build_mix_url("a/b"), "/api/hub/music/mixes/a%2Fb");
    }

    #[test]
    fn evaluate_mix_state_and_playable_index_skip_unavailable_tracks() {
        let empty = MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "mix:discovery".into(),
                title: "Discovery Mix".into(),
                ..Default::default()
            },
            items: Vec::new(),
            ..Default::default()
        };
        assert!(matches!(evaluate_mix_state(empty), MixState::Empty(_)));

        let page = MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "mix:favorites".into(),
                title: "Favorites Mix".into(),
                track_count: 4,
                ..Default::default()
            },
            items: vec![
                mk_item("trk_1", false),
                mk_item("trk_2", true),
                mk_item("trk_3", false),
                mk_item("trk_4", false),
            ],
            ..Default::default()
        };
        let playable = playable_mix_tracks(&page);
        let refs: Vec<&str> = playable.iter().map(|t| t.track_ref.as_str()).collect();
        assert_eq!(refs, vec!["trk_1", "trk_3", "trk_4"]);
        assert_eq!(playable_start_index(&page, 0), Some(0));
        assert_eq!(playable_start_index(&page, 1), None);
        assert_eq!(playable_start_index(&page, 2), Some(1));
        assert_eq!(playable_start_index(&page, 3), Some(2));
        assert_eq!(playable_start_index(&page, 99), None);
    }

    #[test]
    fn format_mix_meta_covers_edge_cases() {
        assert_eq!(format_mix_meta(0, None), "0 songs");
        assert_eq!(format_mix_meta(1, Some(185_000)), "1 song, 3 min");
        assert_eq!(format_mix_meta(12, Some(3_600_000)), "12 songs, 1 hr");
        assert_eq!(
            format_mix_meta(25, Some(5_040_000)),
            "25 songs, 1 hr 24 min"
        );
    }

    #[test]
    fn warming_up_mix_is_distinguished_from_empty_and_ready() {
        let warming = MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "mix:chill".into(),
                title: "Chill Mix".into(),
                description: "Getting this mix ready. Songs will appear here automatically.".into(),
                updated_at: None,
                ..Default::default()
            },
            items: Vec::new(),
            ..Default::default()
        };
        assert!(is_mix_warming_up(&warming));
        assert!(matches!(
            evaluate_mix_state(warming),
            MixState::WarmingUp(_)
        ));

        let ready = MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "mix:chill".into(),
                title: "Chill Mix".into(),
                description: "Getting this mix ready".into(),
                track_count: 1,
                ..Default::default()
            },
            items: vec![mk_item("trk_c1", false)],
            ..Default::default()
        };
        assert!(!is_mix_warming_up(&ready));
        assert!(matches!(evaluate_mix_state(ready), MixState::Ready(_)));
    }
}
