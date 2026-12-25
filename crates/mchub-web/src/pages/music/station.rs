//! `/music/station/{id}` Personal, artist, and song station page, endless pagination,
//! CRUD actions, and `start_station` integration.

use leptos::prelude::*;
use mchub_models::{
    MusicArt, MusicCreateStationRequest, MusicItem, MusicRadioPage, MusicStation, MusicTrack,
};
use std::collections::HashSet;
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_post, encode_uri_component, get_json_cancellable, ApiErr, RequestCanceler,
};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    collect_unique_music_arts, MusicArtwork, MusicBackLink, MusicEmptyState, PersonalStationCover,
    TrackRow, PERSONAL_STATION_ID,
};
use crate::music::music_ctx;
use crate::music::state::MusicStationSeed;
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicSectionHead};
use crate::pages::music::for_you::{classify_api_error, PersonalError, PersonalErrorBanner};
use crate::pages::music::home::browse::{is_station_current, play_pause_label, DetailHead};
use crate::pages::tube_views::go;

/// Maximum number of preview tracks retained in memory on the station detail page.
pub const STATION_PREVIEW_CAP: usize = 200;

/// Builds the API URL for loading one page of a station's tracks.
pub fn build_station_tracks_url(id: &str, cursor: Option<&str>) -> String {
    let base = format!(
        "/api/hub/music/stations/{}/tracks",
        encode_uri_component(id.trim())
    );
    match cursor.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => format!("{base}?cursor={}", encode_uri_component(c)),
        None => base,
    }
}

/// Builds the API URL for deleting a saved station.
pub fn build_station_delete_url(id: &str) -> String {
    format!(
        "/api/hub/music/stations/{}",
        encode_uri_component(id.trim())
    )
}

/// Only user-saved stations (`stn_*`) may be deleted; the virtual `"personal"` station
/// and ephemeral `"artist:*"` / `"track:*"` seeds cannot be deleted.
pub fn can_delete_station(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && trimmed != "personal"
        && !trimmed.starts_with("artist:")
        && !trimmed.starts_with("track:")
}

/// Fallback heading before station metadata loads (or for ephemeral station seeds).
pub fn fallback_station_title(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed == "personal" {
        return "Your Station".to_string();
    }
    if trimmed.starts_with("artist:") {
        return "Artist Station".to_string();
    }
    if trimmed.starts_with("track:") {
        return "Song Station".to_string();
    }
    "Station".to_string()
}

/// Maps a station route ID onto [`MusicStationSeed`] so `MusicUiContext::start_station`
/// plays endlessly through `/api/hub/music/stations/{id}/tracks`.
pub fn station_seed_for_id(id: &str) -> MusicStationSeed {
    MusicStationSeed::Station(id.trim().to_string())
}

/// Appends tracks from a subsequent endless station page while skipping duplicate `track_ref`s
/// already shown and honoring [`STATION_PREVIEW_CAP`]. Returns count of newly added tracks.
pub fn merge_station_tracks(existing: &mut Vec<MusicTrack>, incoming: Vec<MusicTrack>) -> usize {
    let mut seen: HashSet<String> = existing.iter().map(|t| t.track_ref.clone()).collect();
    let mut added = 0usize;
    for track in incoming {
        if existing.len() >= STATION_PREVIEW_CAP {
            break;
        }
        if seen.insert(track.track_ref.clone()) {
            existing.push(track);
            added += 1;
        }
    }
    added
}

/// Lifecycle state for `/music/station/{id}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StationState {
    #[default]
    Loading,
    Ready {
        station: Option<MusicStation>,
        tracks: Vec<MusicTrack>,
        next_cursor: Option<String>,
    },
    Empty {
        station: Option<MusicStation>,
    },
    Error(PersonalError),
}

/// Evaluates loaded station metadata + initial tracks page into [`StationState`].
pub fn evaluate_station_state(station: Option<MusicStation>, page: MusicRadioPage) -> StationState {
    if page.tracks.is_empty() {
        StationState::Empty { station }
    } else {
        StationState::Ready {
            station,
            tracks: page.tracks,
            next_cursor: page.next_cursor,
        }
    }
}

/// Creates (or deduplicates) a saved station via `POST /api/hub/music/stations`.
pub async fn create_saved_station(
    seed_kind: &str,
    seed_id: &str,
    title: Option<String>,
) -> Result<MusicStation, ApiErr> {
    let req = MusicCreateStationRequest {
        seed_kind: seed_kind.trim().to_string(),
        seed_id: seed_id.trim().to_string(),
        title: title.and_then(|t| {
            let trimmed = t.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }),
    };
    api_post("/api/hub/music/stations", &req).await
}

/// Reactive data loader, endless pager, and CRUD controller for `/music/station/{id}`.
#[derive(Clone, Copy)]
pub struct StationController {
    pub state: RwSignal<StationState>,
    pub loading_more: RwSignal<bool>,
    pub deleting: RwSignal<bool>,
    pub action_error: RwSignal<Option<PersonalError>>,
    canceler: StoredValue<RequestCanceler, LocalStorage>,
    more_canceler: StoredValue<RequestCanceler, LocalStorage>,
}

impl StationController {
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(StationState::Loading),
            loading_more: RwSignal::new(false),
            deleting: RwSignal::new(false),
            action_error: RwSignal::new(None),
            canceler: StoredValue::new_local(RequestCanceler::new()),
            more_canceler: StoredValue::new_local(RequestCanceler::new()),
        }
    }

    pub fn load(&self, id: String) {
        self.state.set(StationState::Loading);
        self.loading_more.set(false);
        self.action_error.set(None);
        if let Some(mc) = self.more_canceler.try_get_value() {
            mc.abort();
        }
        let Some(canceler) = self.canceler.try_get_value() else {
            return;
        };
        let tracks_url = build_station_tracks_url(&id, None);
        let this = *self;
        spawn_local(async move {
            let tracks_res = get_json_cancellable::<MusicRadioPage>(&tracks_url, &canceler).await;
            let Some(tracks_outcome) = tracks_res else {
                return;
            };
            let page = match tracks_outcome {
                Ok(p) => p,
                Err(err) => {
                    let _ = this
                        .state
                        .try_set(StationState::Error(classify_api_error(&err)));
                    return;
                }
            };
            // Best-effort metadata lookup from `/api/hub/music/stations` (non-fatal if absent).
            let station = crate::api::api_get::<Vec<MusicStation>>("/api/hub/music/stations")
                .await
                .ok()
                .and_then(|list| list.into_iter().find(|s| s.id == id));
            let _ = this.state.try_set(evaluate_station_state(station, page));
        });
    }

    /// Loads the next page of tracks for endless station browsing.
    pub fn load_more(&self, id: String) {
        if self.loading_more.get_untracked() {
            return;
        }
        let cursor = self.state.with_untracked(|s| match s {
            StationState::Ready {
                tracks,
                next_cursor,
                ..
            } if tracks.len() < STATION_PREVIEW_CAP => next_cursor.clone(),
            _ => None,
        });
        let Some(cursor) = cursor else { return };
        let Some(canceler) = self.more_canceler.try_get_value() else {
            return;
        };
        self.loading_more.set(true);
        self.action_error.set(None);
        let url = build_station_tracks_url(&id, Some(&cursor));
        let this = *self;
        spawn_local(async move {
            let outcome = get_json_cancellable::<MusicRadioPage>(&url, &canceler).await;
            let _ = this.loading_more.try_set(false);
            let Some(res) = outcome else {
                return;
            };
            match res {
                Ok(page) => {
                    this.state.update(|st| {
                        if let StationState::Ready {
                            tracks,
                            next_cursor,
                            ..
                        } = st
                        {
                            let added = merge_station_tracks(tracks, page.tracks);
                            *next_cursor = if added > 0 && tracks.len() < STATION_PREVIEW_CAP {
                                page.next_cursor
                            } else {
                                None
                            };
                        }
                    });
                }
                Err(err) => {
                    let _ = this.action_error.try_set(Some(classify_api_error(&err)));
                }
            }
        });
    }

    /// Starts endless playback through `MusicUiContext::start_station`.
    pub fn start_endless(&self, id: &str) {
        if let Some(music) = music_ctx() {
            music.start_station(station_seed_for_id(id));
        }
    }

    /// Deletes a saved station and navigates back to `/music/radio` on success.
    pub fn delete_saved(&self, id: String) {
        if !can_delete_station(&id) || self.deleting.get_untracked() {
            return;
        }
        self.deleting.set(true);
        self.action_error.set(None);
        let url = build_station_delete_url(&id);
        let this = *self;
        let app = crate::app();
        spawn_local(async move {
            let res = api_delete::<serde_json::Value>(&url).await;
            let _ = this.deleting.try_set(false);
            match res {
                Ok(_) => {
                    app.show_toast("ok", "Station removed.");
                    app.navigate("/music/radio");
                }
                Err(err) => {
                    app.show_toast("bad", &classify_api_error(&err).message);
                }
            }
        });
    }

    pub fn abort(&self) {
        if let Some(c) = self.canceler.try_get_value() {
            c.abort();
        }
        if let Some(c) = self.more_canceler.try_get_value() {
            c.abort();
        }
    }
}

impl Default for StationController {
    fn default() -> Self {
        Self::new()
    }
}

fn station_cover(id: &str, art: Option<MusicArt>, tiles: Vec<MusicArt>, title: &str) -> AnyView {
    if id == PERSONAL_STATION_ID {
        return view! { <PersonalStationCover /> }.into_any();
    }
    view! { <MusicArtwork art=art tiles=tiles alt=title.to_string() size=240 /> }.into_any()
}

#[component]
pub fn MusicStationPage(id: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let controller = StationController::new();
    let confirm_delete = RwSignal::new(false);
    let id_sv = StoredValue::new(id);

    Effect::new(move |_| {
        confirm_delete.set(false);
        controller.load(id_sv.get_value());
    });

    on_cleanup(move || controller.abort());

    let is_current = Memo::new(move |_| id_sv.with_value(|id| is_station_current(music, id)));
    let is_playing = Memo::new(move |_| is_current.get() && music.is_some_and(|m| m.playing.get()));
    let play_or_pause = move |_| match music {
        Some(m) if is_current.get_untracked() => m.toggle(),
        _ => id_sv.with_value(|id| controller.start_endless(id)),
    };

    view! {
        <section class="mu-section mu-p-station-page">
            <MusicBackLink fallback_href="/music/radio" label="Radio" />
            {move || match controller.state.get() {
                StationState::Loading => view! {
                    <MusicLoading kind=MusicLoadingKind::Detail />
                }.into_any(),
                StationState::Empty { station } => {
                    let title = station
                        .as_ref()
                        .map(|s| s.title.clone())
                        .unwrap_or_else(|| id_sv.with_value(|s| fallback_station_title(s)));
                    view! {
                        <DetailHead
                            cover=id_sv.with_value(|id| station_cover(id, station.and_then(|s| s.art), Vec::new(), &title))
                            title=title
                            facts="Never stops playing"
                            class="mu-p-station-head"
                        />
                        <MusicEmptyState
                            icon=IconName::Radio
                            title="No songs on this station yet"
                            hint="Play a few songs first, then this station knows what you like."
                        >
                            <a
                                href="/music/radio"
                                class="af-v2-btn"
                                on:click=go(app, "/music/radio".to_string())
                            >
                                "See all stations"
                            </a>
                        </MusicEmptyState>
                    }.into_any()
                }
                StationState::Error(err) => view! {
                    <PersonalErrorBanner
                        err=err
                        what="this station"
                        on_retry=Callback::new(move |()| controller.load(id_sv.get_value()))
                    />
                }.into_any(),
                StationState::Ready {
                    station,
                    tracks,
                    next_cursor,
                } => {
                    let sid = id_sv.get_value();
                    let title = station
                        .as_ref()
                        .map(|s| s.title.clone())
                        .unwrap_or_else(|| fallback_station_title(&sid));
                    let about = station
                        .as_ref()
                        .and_then(|s| s.subtitle.clone())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "Your favorites and songs like them".to_string());
                    let covers =
                        collect_unique_music_arts(tracks.iter().map(|t| MusicItem::Track(t.clone())).collect::<Vec<_>>().iter(), 4);
                    let cover = station_cover(&sid, station.and_then(|s| s.art), covers, &title);
                    let count = tracks.len();
                    let has_more = next_cursor.is_some() && count < STATION_PREVIEW_CAP;
                    let deletable = can_delete_station(&sid);
                    let all_tracks = Arc::new(tracks.clone());
                    let queue_src = format!("station:{sid}");

                    view! {
                        <>
                            <DetailHead
                                cover=cover
                                title=title
                                facts=about
                                class="mu-p-station-head"
                            >
                                <button type="button" class="af-v2-btn-primary" on:click=play_or_pause>
                                    {play_pause_label(is_playing)}
                                </button>
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    on:click=move |_| controller.load(id_sv.get_value())
                                >
                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                    <span>"Refresh"</span>
                                </button>
                                <Show when=move || deletable && !confirm_delete.get()>
                                    <button
                                        type="button"
                                        class="af-v2-icon-btn"
                                        data-variant="ghost"
                                        aria-label="Delete Station"
                                        title="Delete Station"
                                        on:click=move |_| confirm_delete.set(true)
                                    >
                                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                                    </button>
                                </Show>
                                <Show when=move || deletable && confirm_delete.get()>
                                    <div class="mu-detail-confirm">
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            data-tone="bad"
                                            disabled=move || controller.deleting.get()
                                            on:click=move |_| controller.delete_saved(id_sv.get_value())
                                        >
                                            {move || if controller.deleting.get() { "Deleting…" } else { "Confirm Delete" }}
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            data-variant="ghost"
                                            on:click=move |_| confirm_delete.set(false)
                                        >
                                            "Cancel"
                                        </button>
                                    </div>
                                </Show>
                            </DetailHead>

                            {move || controller.action_error.get().map(|err| view! {
                                <PersonalErrorBanner err=err what="more songs" />
                            })}

                            <section class="mu-shelf">
                                <MusicSectionHead title="Coming Up" />
                                <div class="mu-track-list">
                                    {tracks
                                        .into_iter()
                                        .enumerate()
                                        .map(|(i, t)| {
                                            let mk = format!("stn:{sid}:{}:{i}", t.track_ref);
                                            view! {
                                                <TrackRow
                                                    track=t
                                                    index=i as u32 + 1
                                                    queue_tracks=all_tracks.clone()
                                                    queue_index=i
                                                    queue_source=queue_src.clone()
                                                    menu_key=mk
                                                />
                                            }
                                        })
                                        .collect_view()}
                                </div>
                            </section>

                            <Show when=move || has_more>
                                <div class="mu-br-load-more-row">
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        disabled=move || controller.loading_more.get()
                                        on:click=move |_| controller.load_more(id_sv.get_value())
                                    >
                                        {move || if controller.loading_more.get() { "Loading more…" } else { "Load More" }}
                                    </button>
                                </div>
                            </Show>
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

    fn trk(id: &str) -> MusicTrack {
        MusicTrack {
            track_ref: id.to_string(),
            title: format!("Title {id}"),
            ..Default::default()
        }
    }

    #[test]
    fn station_urls_and_delete_permissions_are_strict() {
        assert_eq!(
            build_station_tracks_url("personal", None),
            "/api/hub/music/stations/personal/tracks"
        );
        assert_eq!(
            build_station_tracks_url("stn_1", Some("p1")),
            "/api/hub/music/stations/stn_1/tracks?cursor=p1"
        );
        assert_eq!(
            build_station_tracks_url("track:yt:abcDEF01234", Some("  ")),
            "/api/hub/music/stations/track%3Ayt%3AabcDEF01234/tracks"
        );
        assert_eq!(
            build_station_delete_url("stn_abc"),
            "/api/hub/music/stations/stn_abc"
        );

        assert!(!can_delete_station("personal"));
        assert!(!can_delete_station("artist:art_1"));
        assert!(!can_delete_station("track:trk_1"));
        assert!(!can_delete_station("  "));
        assert!(can_delete_station("stn_abc123"));
    }

    #[test]
    fn merge_station_tracks_deduplicates_and_enforces_cap() {
        let mut list = vec![trk("trk_1"), trk("trk_2")];
        let added = merge_station_tracks(&mut list, vec![trk("trk_2"), trk("trk_3"), trk("trk_4")]);
        assert_eq!(added, 2);
        let ids: Vec<&str> = list.iter().map(|t| t.track_ref.as_str()).collect();
        assert_eq!(ids, vec!["trk_1", "trk_2", "trk_3", "trk_4"]);

        // Cap enforcement at STATION_PREVIEW_CAP
        let big: Vec<MusicTrack> = (0..(STATION_PREVIEW_CAP + 30))
            .map(|i| trk(&format!("trk_cap_{i}")))
            .collect();
        let _ = merge_station_tracks(&mut list, big);
        assert_eq!(list.len(), STATION_PREVIEW_CAP);
    }

    #[test]
    fn station_seed_and_titles_handle_personal_artist_track_and_saved() {
        assert_eq!(
            station_seed_for_id("personal"),
            MusicStationSeed::Station("personal".to_string())
        );
        assert_eq!(fallback_station_title("personal"), "Your Station");
        assert_eq!(fallback_station_title("artist:art_1"), "Artist Station");
        assert_eq!(fallback_station_title("track:trk_1"), "Song Station");
    }
}
