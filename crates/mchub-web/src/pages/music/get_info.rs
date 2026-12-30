//! Track "Get Info" metadata override dialog (single and multi-song edit),
//! interactive 5-star rating control, and "Find Replacement" dialog for unavailable songs.

use leptos::prelude::*;
use mchub_models::{
    is_valid_yt_video_id, MusicSearchResponse, MusicTrack, MusicTrackFavoriteRequest,
    MusicTrackHiddenRequest, MusicTrackRatingRequest, MusicTrackReplaceRequest,
};
use serde::Serialize;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_get, api_patch, api_post, api_put, encode_uri_component, fmt_date_time, fmt_relative_time,
};
use crate::components::Callout;
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, ExplicitBadge, MusicArtwork, MusicArtworkShape,
};
use crate::music::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind};

/// Wire payload for `PATCH /api/hub/music/tracks/{ref}/info`.
///
/// Outer `None` omits the field (preserving existing values during multi-song edits);
/// `Some(None)` sends explicit JSON `null` to clear a user override;
/// `Some(Some(v))` sets the override to `v`.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct TrackInfoWirePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genre: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<Option<u16>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_no: Option<Option<u16>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_no: Option<Option<u16>>,
}

impl TrackInfoWirePatch {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.album.is_none()
            && self.genre.is_none()
            && self.composer.is_none()
            && self.year.is_none()
            && self.disc_no.is_none()
            && self.track_no.is_none()
    }
}

/// Aggregated initial state for single or multi-song Get Info editing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MultiInfoSummary {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub year: Option<String>,
    pub disc_no: Option<String>,
    pub track_no: Option<String>,
    pub title_mixed: bool,
    pub artist_mixed: bool,
    pub album_mixed: bool,
    pub genre_mixed: bool,
    pub composer_mixed: bool,
    pub year_mixed: bool,
    pub disc_mixed: bool,
    pub track_mixed: bool,
    /// `Some(true)` if all favorited, `Some(false)` if none, `None` if mixed.
    pub favorite: Option<bool>,
    /// `Some(true)` if all hidden, `Some(false)` if none, `None` if mixed.
    pub hidden: Option<bool>,
    /// `Some(r)` if every selected track shares the same rating (`Option<u8>`), else `None` (mixed).
    pub rating: Option<Option<u8>>,
}

fn aggregate_opt_str<I>(mut iter: I) -> (Option<String>, bool)
where
    I: Iterator<Item = String>,
{
    let Some(first) = iter.next() else {
        return (None, false);
    };
    for next in iter {
        if next != first {
            return (None, true);
        }
    }
    (Some(first), false)
}

/// Computes shared vs mixed field values across 1..N tracks for the Get Info dialog.
pub fn compute_multi_info_fields(tracks: &[MusicTrack]) -> MultiInfoSummary {
    if tracks.is_empty() {
        return MultiInfoSummary::default();
    }
    let (title, title_mixed) = aggregate_opt_str(tracks.iter().map(|t| t.title.clone()));
    let (artist, artist_mixed) = aggregate_opt_str(tracks.iter().map(MusicTrack::artist_display));
    let (album, album_mixed) = aggregate_opt_str(
        tracks
            .iter()
            .map(|t| t.album.as_ref().map(|a| a.name.clone()).unwrap_or_default()),
    );
    let (genre, genre_mixed) =
        aggregate_opt_str(tracks.iter().map(|t| t.genre.clone().unwrap_or_default()));
    let (composer, composer_mixed) = aggregate_opt_str(
        tracks
            .iter()
            .map(|t| t.composer.clone().unwrap_or_default()),
    );
    let (year, year_mixed) = aggregate_opt_str(
        tracks
            .iter()
            .map(|t| t.year.map(|v| v.to_string()).unwrap_or_default()),
    );
    let (disc_no, disc_mixed) = aggregate_opt_str(
        tracks
            .iter()
            .map(|t| t.disc_no.map(|v| v.to_string()).unwrap_or_default()),
    );
    let (track_no, track_mixed) = aggregate_opt_str(
        tracks
            .iter()
            .map(|t| t.track_no.map(|v| v.to_string()).unwrap_or_default()),
    );

    let first_fav = tracks[0].state.favorite;
    let favorite = tracks
        .iter()
        .all(|t| t.state.favorite == first_fav)
        .then_some(first_fav);

    let first_hidden = tracks[0].state.hidden;
    let hidden = tracks
        .iter()
        .all(|t| t.state.hidden == first_hidden)
        .then_some(first_hidden);

    let first_rating = tracks[0].state.rating;
    let rating = tracks
        .iter()
        .all(|t| t.state.rating == first_rating)
        .then_some(first_rating);

    MultiInfoSummary {
        title,
        artist,
        album,
        genre,
        composer,
        year,
        disc_no,
        track_no,
        title_mixed,
        artist_mixed,
        album_mixed,
        genre_mixed,
        composer_mixed,
        year_mixed,
        disc_mixed,
        track_mixed,
        favorite,
        hidden,
        rating,
    }
}

/// Extracts an 11-character YouTube video ID from a raw ID or YouTube / YouTube Music URL.
pub fn extract_youtube_video_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(vid) = trimmed.strip_prefix("yt:") {
        return is_valid_yt_video_id(vid).then(|| vid.to_string());
    }
    if is_valid_yt_video_id(trimmed) {
        return Some(trimmed.to_string());
    }

    // Parse common YouTube / YouTube Music URL forms without external URL crates.
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let (authority, rest) = without_scheme.split_once('/')?;
    let host = authority
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    let allowed_host = matches!(
        host.as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtu.be"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com"
    );
    if !allowed_host {
        return None;
    }

    let (path, query_and_hash) = rest.split_once('?').unwrap_or((rest, ""));
    let path_clean = path.split('#').next().unwrap_or(path);
    let query = query_and_hash.split('#').next().unwrap_or("");

    if host == "youtu.be" {
        let seg = path_clean.split('/').next().unwrap_or("");
        return is_valid_yt_video_id(seg).then(|| seg.to_string());
    }

    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "v" && is_valid_yt_video_id(v) {
                return Some(v.to_string());
            }
        }
    }

    let segs: Vec<&str> = path_clean.split('/').filter(|s| !s.is_empty()).collect();
    if let ["shorts" | "embed" | "live", id, ..] = segs.as_slice() {
        if is_valid_yt_video_id(id) {
            return Some((*id).to_string());
        }
    }

    None
}

/// The day a song came into the library, without the time.
fn added_day(iso: &str) -> String {
    let when = fmt_date_time(iso);
    when.split(" · ").next().unwrap_or(&when).to_string()
}

/// Interactive accessible 5-star rating control.
/// Clicking the currently selected star clears the rating back to `None`.
#[component]
pub fn StarRatingControl(
    #[prop(into)] rating: Signal<Option<u8>>,
    on_change: Callback<Option<u8>>,
    #[prop(optional, into)] label: String,
    #[prop(optional)] compact: bool,
    #[prop(optional)] disabled: Signal<bool>,
) -> impl IntoView {
    let base_label = if label.is_empty() {
        "song".to_string()
    } else {
        label
    };
    let cls = if compact {
        "mu-stars mu-stars--compact"
    } else {
        "mu-stars"
    };

    view! {
        <div
            class=cls
            role="radiogroup"
            aria-label=format!("Star rating for {base_label}")
            on:click=move |ev| ev.stop_propagation()
        >
            {(1u8..=5u8)
                .map(|star| {
                    let lbl = base_label.clone();
                    view! {
                        <button
                            type="button"
                            class="mu-star-btn"
                            role="radio"
                            disabled=move || disabled.get()
                            data-filled=move || rating.get().is_some_and(|r| r >= star).to_string()
                            aria-checked=move || (rating.get() == Some(star)).to_string()
                            aria-label=move || {
                                if rating.get() == Some(star) {
                                    format!("Clear {star}-star rating for {lbl}")
                                } else {
                                    format!(
                                        "Rate {lbl} {star} {}",
                                        if star == 1 { "star" } else { "stars" }
                                    )
                                }
                            }
                            on:click=move |ev| {
                                ev.stop_propagation();
                                let cur = rating.get_untracked();
                                let next = if cur == Some(star) { None } else { Some(star) };
                                on_change.run(next);
                            }
                        >
                            <Icon name=IconName::Star class="af-icon--sm" />
                        </button>
                    }
                })
                .collect_view()}
        </div>
    }
}

/// Single-song and multi-song "Get Info" metadata override modal (`PATCH /tracks/{ref}/info`,
/// plus favorite, 5-star rating, and hide toggles).
#[component]
pub fn GetInfoModal(
    tracks: RwSignal<Vec<MusicTrack>>,
    on_saved: Callback<Vec<MusicTrack>>,
    #[prop(optional)] on_request_replace: Option<Callback<MusicTrack>>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);

    // Form field signals
    let title_val = RwSignal::new(String::new());
    let artist_val = RwSignal::new(String::new());
    let album_val = RwSignal::new(String::new());
    let genre_val = RwSignal::new(String::new());
    let composer_val = RwSignal::new(String::new());
    let year_val = RwSignal::new(String::new());
    let disc_val = RwSignal::new(String::new());
    let track_no_val = RwSignal::new(String::new());

    // Dirty flags: untouched fields (especially "Mixed" in multi-song edit) are omitted from PATCH.
    let title_dirty = RwSignal::new(false);
    let artist_dirty = RwSignal::new(false);
    let album_dirty = RwSignal::new(false);
    let genre_dirty = RwSignal::new(false);
    let composer_dirty = RwSignal::new(false);
    let year_dirty = RwSignal::new(false);
    let disc_dirty = RwSignal::new(false);
    let track_no_dirty = RwSignal::new(false);

    // State toggles
    let fav_val = RwSignal::new(None::<bool>);
    let fav_dirty = RwSignal::new(false);
    let hidden_val = RwSignal::new(None::<bool>);
    let hidden_dirty = RwSignal::new(false);
    let rating_val = RwSignal::new(None::<Option<u8>>);
    let rating_dirty = RwSignal::new(false);
    let edited = move || {
        [
            title_dirty,
            artist_dirty,
            album_dirty,
            genre_dirty,
            composer_dirty,
            year_dirty,
            disc_dirty,
            track_no_dirty,
            fav_dirty,
            hidden_dirty,
            rating_dirty,
        ]
        .iter()
        .any(|dirty| dirty.get())
    };

    let summary = RwSignal::new(MultiInfoSummary::default());
    let saving = RwSignal::new(false);
    let progress_text = RwSignal::new(String::new());
    let error_msg = RwSignal::new(None::<String>);

    // Sync form state whenever modal opens with new tracks.
    Effect::new(move |_| {
        let list = tracks.get();
        if list.is_empty() {
            return;
        }
        let s = compute_multi_info_fields(&list);
        title_val.set(s.title.clone().unwrap_or_default());
        artist_val.set(s.artist.clone().unwrap_or_default());
        album_val.set(s.album.clone().unwrap_or_default());
        genre_val.set(s.genre.clone().unwrap_or_default());
        composer_val.set(s.composer.clone().unwrap_or_default());
        year_val.set(s.year.clone().unwrap_or_default());
        disc_val.set(s.disc_no.clone().unwrap_or_default());
        track_no_val.set(s.track_no.clone().unwrap_or_default());

        title_dirty.set(false);
        artist_dirty.set(false);
        album_dirty.set(false);
        genre_dirty.set(false);
        composer_dirty.set(false);
        year_dirty.set(false);
        disc_dirty.set(false);
        track_no_dirty.set(false);

        fav_val.set(s.favorite);
        fav_dirty.set(false);
        hidden_val.set(s.hidden);
        hidden_dirty.set(false);
        rating_val.set(s.rating);
        rating_dirty.set(false);

        summary.set(s);
        error_msg.set(None);
        progress_text.set(String::new());
    });

    let close = move || {
        if !saving.get_untracked() {
            tracks.set(Vec::new());
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && !tracks.with_untracked(Vec::is_empty) && !saving.get_untracked()
        {
            tracks.set(Vec::new());
        }
    });
    on_cleanup(move || esc_handle.remove());

    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if saving.get_untracked() {
            return;
        }
        let current_tracks = tracks.get_untracked();
        if current_tracks.is_empty() {
            return;
        }
        let multi = current_tracks.len() > 1;

        let parse_opt_u16 =
            |raw: &str, name: &str, min: u16, max: u16| -> Result<Option<u16>, String> {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                let val = trimmed.parse::<u16>().map_err(|_| {
                    format!("{name} must be a whole number between {min} and {max}.")
                })?;
                if val < min || val > max {
                    return Err(format!("{name} must be between {min} and {max}."));
                }
                Ok(Some(val))
            };

        let mut patch = TrackInfoWirePatch::default();
        if !multi && title_dirty.get_untracked() {
            let v = title_val.get_untracked();
            patch.title = Some(if v.trim().is_empty() { None } else { Some(v) });
        }
        if artist_dirty.get_untracked() {
            let v = artist_val.get_untracked();
            patch.artist = Some(if v.trim().is_empty() { None } else { Some(v) });
        }
        if album_dirty.get_untracked() {
            let v = album_val.get_untracked();
            patch.album = Some(if v.trim().is_empty() { None } else { Some(v) });
        }
        if genre_dirty.get_untracked() {
            let v = genre_val.get_untracked();
            patch.genre = Some(if v.trim().is_empty() { None } else { Some(v) });
        }
        if composer_dirty.get_untracked() {
            let v = composer_val.get_untracked();
            patch.composer = Some(if v.trim().is_empty() { None } else { Some(v) });
        }
        if year_dirty.get_untracked() {
            match parse_opt_u16(&year_val.get_untracked(), "Year", 1000, 2999) {
                Ok(v) => patch.year = Some(v),
                Err(msg) => {
                    error_msg.set(Some(msg));
                    return;
                }
            }
        }
        if disc_dirty.get_untracked() {
            match parse_opt_u16(&disc_val.get_untracked(), "Disc number", 1, 999) {
                Ok(v) => patch.disc_no = Some(v),
                Err(msg) => {
                    error_msg.set(Some(msg));
                    return;
                }
            }
        }
        if !multi && track_no_dirty.get_untracked() {
            match parse_opt_u16(&track_no_val.get_untracked(), "Track number", 1, 9999) {
                Ok(v) => patch.track_no = Some(v),
                Err(msg) => {
                    error_msg.set(Some(msg));
                    return;
                }
            }
        }

        let fav_change = fav_dirty
            .get_untracked()
            .then(|| fav_val.get_untracked())
            .flatten();
        let hidden_change = hidden_dirty
            .get_untracked()
            .then(|| hidden_val.get_untracked())
            .flatten();
        let rating_change = rating_dirty
            .get_untracked()
            .then(|| rating_val.get_untracked())
            .flatten();

        if patch.is_empty()
            && fav_change.is_none()
            && hidden_change.is_none()
            && rating_change.is_none()
        {
            tracks.set(Vec::new());
            return;
        }

        saving.set(true);
        error_msg.set(None);
        let total = current_tracks.len();
        spawn_local(async move {
            let mut updated_tracks = Vec::with_capacity(total);
            let mut first_err: Option<String> = None;

            for (idx, trk) in current_tracks.into_iter().enumerate() {
                if total > 1 {
                    let _ = progress_text.try_set(format!("Saving {} of {total} songs…", idx + 1));
                }
                let mut latest = trk.clone();
                let encoded = encode_uri_component(&trk.track_ref);

                if !patch.is_empty() {
                    let url = format!("/api/hub/music/tracks/{encoded}/info");
                    match api_patch::<TrackInfoWirePatch, MusicTrack>(&url, &patch).await {
                        Ok(t) => latest = t,
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e.message);
                            }
                            continue;
                        }
                    }
                }
                if let Some(fav) = fav_change {
                    let url = format!("/api/hub/music/tracks/{encoded}/favorite");
                    match api_put::<MusicTrackFavoriteRequest, MusicTrack>(
                        &url,
                        &MusicTrackFavoriteRequest { favorite: fav },
                    )
                    .await
                    {
                        Ok(t) => latest = t,
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e.message);
                            }
                        }
                    }
                }
                if let Some(rating) = rating_change {
                    let url = format!("/api/hub/music/tracks/{encoded}/rating");
                    match api_put::<MusicTrackRatingRequest, MusicTrack>(
                        &url,
                        &MusicTrackRatingRequest { rating },
                    )
                    .await
                    {
                        Ok(t) => latest = t,
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e.message);
                            }
                        }
                    }
                }
                if let Some(hidden) = hidden_change {
                    let url = format!("/api/hub/music/tracks/{encoded}/hidden");
                    match api_put::<MusicTrackHiddenRequest, MusicTrack>(
                        &url,
                        &MusicTrackHiddenRequest { hidden },
                    )
                    .await
                    {
                        Ok(t) => latest = t,
                        Err(e) => {
                            if first_err.is_none() {
                                first_err = Some(e.message);
                            }
                        }
                    }
                }
                updated_tracks.push(latest);
            }

            let _ = saving.try_set(false);
            let _ = progress_text.try_set(String::new());

            if !updated_tracks.is_empty() {
                let _ = on_saved.try_run(updated_tracks.clone());
            }
            if let Some(err) = first_err {
                let _ = error_msg.try_set(Some(err));
            } else {
                let msg = if total == 1 {
                    "Song info saved."
                } else {
                    "Updated song info for selection."
                };
                app.show_toast("ok", msg);
                let _ = tracks.try_set(Vec::new());
            }
        });
    };

    view! {
        <Show when=move || !tracks.with(Vec::is_empty)>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        close();
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mu-dlg mu-info-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-get-info-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    {move || {
                        let list = tracks.get();
                        let count = list.len();
                        let multi = count > 1;
                        let first = list.first().cloned().unwrap_or_default();
                        let s = summary.get();
                        let art_tiles: Vec<_> = list
                            .iter()
                            .filter_map(|t| t.art.clone())
                            .take(4)
                            .collect();

                        view! {
                            <div class="mh-dialog-head">
                                <div class="mu-info-head-row">
                                    {if multi {
                                        view! {
                                            <MusicArtwork
                                                art=first.art.clone()
                                                tiles=art_tiles
                                                alt=format!("{count} songs")
                                                size=56
                                                shape=MusicArtworkShape::Square
                                            />
                                        }.into_any()
                                    } else {
                                        view! {
                                            <MusicArtwork
                                                art=first.art.clone()
                                                alt=first.title.clone()
                                                size=56
                                                shape=MusicArtworkShape::Square
                                            />
                                        }.into_any()
                                    }}
                                    <div class="mh-dialog-head-copy">
                                        <h2 id="mu-get-info-title" class="mh-dialog-title">
                                            {if multi {
                                                format!("Get Info · {count} Songs")
                                            } else {
                                                "Get Info".to_string()
                                            }}
                                        </h2>
                                        <p class="mh-dialog-sub">
                                            {if multi {
                                                "Edits apply to all selected songs. Untouched fields stay unchanged.".to_string()
                                            } else {
                                                format!("{} · {}", first.title, first.artist_display())
                                            }}
                                        </p>
                                    </div>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn"
                                    data-variant="ghost"
                                    aria-label="Close Get Info"
                                    disabled=move || saving.get()
                                    on:click=move |_| close()
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </div>

                            <form class="mu-info-form" on:submit=submit>
                                <div class="mh-dialog-body">
                                    {move || error_msg.get().map(|err| view! {
                                        <Callout tone="bad" title="Could not save info" body=err />
                                    })}

                                    {(!multi && first.state.unavailable).then(|| {
                                        let trk_rep = first.clone();
                                        view! {
                                            <Callout
                                                tone="warn"
                                                title="Song unavailable upstream"
                                                body="This song could not be played from YouTube. Find a replacement while keeping plays, ratings, and playlist positions."
                                            >
                                                {on_request_replace.map(|cb| view! {
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=move |_| {
                                                            tracks.set(Vec::new());
                                                            cb.run(trk_rep.clone());
                                                        }
                                                    >
                                                        <Icon name=IconName::Search class="af-icon--sm" />
                                                        <span>"Find Replacement"</span>
                                                    </button>
                                                })}
                                            </Callout>
                                        }
                                    })}

                                    <div class="mu-info-grid">
                                        {(!multi).then(|| view! {
                                            <label class="af-v2-field mu-info-field--full">
                                                <span class="mu-field-label">
                                                    <span>"Title"</span>
                                                    <button
                                                        type="button"
                                                        class="mu-inline-link mu-field-reset"
                                                    data-edited=move || title_dirty.get().to_string()
                                                        on:click=move |_| {
                                                            title_val.set(String::new());
                                                            title_dirty.set(true);
                                                        }
                                                    >
                                                        "Reset"
                                                    </button>
                                                </span>
                                                <input
                                                    type="text"
                                                    class="af-v2-input"
                                                    maxlength="300"
                                                    placeholder="Original title"
                                                    prop:value=move || title_val.get()
                                                    on:input=move |ev| {
                                                        title_val.set(event_target_value(&ev));
                                                        title_dirty.set(true);
                                                    }
                                                />
                                            </label>
                                        })}

                                        <label class="af-v2-field mu-info-field--full">
                                            <span class="mu-field-label">
                                                <span>"Artist"</span>
                                                <button
                                                    type="button"
                                                    class="mu-inline-link mu-field-reset"
                                                    data-edited=move || artist_dirty.get().to_string()
                                                    on:click=move |_| {
                                                        artist_val.set(String::new());
                                                        artist_dirty.set(true);
                                                    }
                                                >
                                                    "Reset"
                                                </button>
                                            </span>
                                            <input
                                                type="text"
                                                class="af-v2-input"
                                                maxlength="300"
                                                placeholder=if s.artist_mixed { "Mixed" } else { "Original artist" }
                                                prop:value=move || artist_val.get()
                                                on:input=move |ev| {
                                                    artist_val.set(event_target_value(&ev));
                                                    artist_dirty.set(true);
                                                }
                                            />
                                        </label>

                                        <label class="af-v2-field mu-info-field--full">
                                            <span class="mu-field-label">
                                                <span>"Album"</span>
                                                <button
                                                    type="button"
                                                    class="mu-inline-link mu-field-reset"
                                                    data-edited=move || album_dirty.get().to_string()
                                                    on:click=move |_| {
                                                        album_val.set(String::new());
                                                        album_dirty.set(true);
                                                    }
                                                >
                                                    "Reset"
                                                </button>
                                            </span>
                                            <input
                                                type="text"
                                                class="af-v2-input"
                                                maxlength="300"
                                                placeholder=if s.album_mixed { "Mixed" } else { "Original album" }
                                                prop:value=move || album_val.get()
                                                on:input=move |ev| {
                                                    album_val.set(event_target_value(&ev));
                                                    album_dirty.set(true);
                                                }
                                            />
                                        </label>

                                        <p class="mu-field-hint mu-info-field--full">
                                            "Empty a title, artist, or album to bring back the original."
                                        </p>

                                        <label class="af-v2-field">
                                            <span class="mu-field-label">
                                                <span>"Genre"</span>
                                            </span>
                                            <input
                                                type="text"
                                                class="af-v2-input"
                                                maxlength="120"
                                                placeholder=if s.genre_mixed { "Mixed" } else { "e.g. Synthwave" }
                                                prop:value=move || genre_val.get()
                                                on:input=move |ev| {
                                                    genre_val.set(event_target_value(&ev));
                                                    genre_dirty.set(true);
                                                }
                                            />
                                        </label>

                                        <label class="af-v2-field">
                                            <span class="mu-field-label">
                                                <span>"Composer"</span>
                                            </span>
                                            <input
                                                type="text"
                                                class="af-v2-input"
                                                maxlength="300"
                                                placeholder=if s.composer_mixed { "Mixed" } else { "Composer name" }
                                                prop:value=move || composer_val.get()
                                                on:input=move |ev| {
                                                    composer_val.set(event_target_value(&ev));
                                                    composer_dirty.set(true);
                                                }
                                            />
                                        </label>

                                        <label class=if multi { "af-v2-field" } else { "af-v2-field mu-info-field--third" }>
                                            <span class="mu-field-label"><span>"Year"</span></span>
                                            <input
                                                type="number"
                                                min="1000"
                                                max="2999"
                                                class="af-v2-input"
                                                placeholder=if s.year_mixed { "Mixed" } else { "YYYY" }
                                                prop:value=move || year_val.get()
                                                on:input=move |ev| {
                                                    year_val.set(event_target_value(&ev));
                                                    year_dirty.set(true);
                                                }
                                            />
                                        </label>

                                        <label class=if multi { "af-v2-field" } else { "af-v2-field mu-info-field--third" }>
                                            <span class="mu-field-label"><span>"Disc"</span></span>
                                            <input
                                                type="number"
                                                min="1"
                                                max="999"
                                                class="af-v2-input"
                                                placeholder=if s.disc_mixed { "Mixed" } else { "1" }
                                                prop:value=move || disc_val.get()
                                                on:input=move |ev| {
                                                    disc_val.set(event_target_value(&ev));
                                                    disc_dirty.set(true);
                                                }
                                            />
                                        </label>

                                        {(!multi).then(|| view! {
                                            <label class="af-v2-field mu-info-field--third">
                                                <span class="mu-field-label"><span>"Track"</span></span>
                                                <input
                                                    type="number"
                                                    min="1"
                                                    max="9999"
                                                    class="af-v2-input"
                                                    placeholder="1"
                                                    prop:value=move || track_no_val.get()
                                                    on:input=move |ev| {
                                                        track_no_val.set(event_target_value(&ev));
                                                        track_no_dirty.set(true);
                                                    }
                                                />
                                            </label>
                                        })}
                                    </div>

                                    <div class="mu-info-prefs-box">
                                        <div class="mu-info-pref-row">
                                            <span class="mu-field-label">
                                                <span>"Rating"</span>
                                                {move || rating_val.get().is_none().then(|| view! {
                                                    <span class="mu-field-mixed">"Mixed"</span>
                                                })}
                                            </span>
                                            <div class="mu-info-rating-controls">
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    data-variant="ghost"
                                                    disabled=move || rating_val.get() == Some(None)
                                                    on:click=move |_| {
                                                        rating_val.set(Some(None));
                                                        rating_dirty.set(true);
                                                    }
                                                >
                                                    "Clear"
                                                </button>
                                                <StarRatingControl
                                                    rating=Signal::derive(move || rating_val.get().flatten())
                                                    disabled=Signal::derive(move || saving.get())
                                                    on_change=Callback::new(move |next| {
                                                        rating_val.set(Some(next));
                                                        rating_dirty.set(true);
                                                    })
                                                />
                                            </div>
                                        </div>

                                        <div class="mu-info-pref-row">
                                            <span class="mu-field-label">
                                                <span>"Favorite"</span>
                                                {move || fav_val.get().is_none().then(|| view! {
                                                    <span class="mu-field-mixed">"Mixed"</span>
                                                })}
                                            </span>
                                            <button
                                                type="button"
                                                role="switch"
                                                class="mh-switch"
                                                class:mh-switch--on=move || fav_val.get() == Some(true)
                                                aria-checked=move || match fav_val.get() {
                                                    Some(true) => "true",
                                                    Some(false) => "false",
                                                    None => "mixed",
                                                }
                                                aria-label="Favorite"
                                                on:click=move |_| {
                                                    let next = fav_val.get_untracked() != Some(true);
                                                    fav_val.set(Some(next));
                                                    fav_dirty.set(true);
                                                }
                                            >
                                                <span class="mh-switch-thumb" aria-hidden="true"></span>
                                            </button>
                                        </div>

                                        <div class="mu-info-pref-row">
                                            <div>
                                                <span class="mu-field-label">
                                                    <span>"Suggest Less"</span>
                                                    {move || hidden_val.get().is_none().then(|| view! {
                                                        <span class="mu-field-mixed">"Mixed"</span>
                                                    })}
                                                </span>
                                                <p class="mu-field-hint">
                                                    "Stays in your library, but not in mixes and autoplay."
                                                </p>
                                            </div>
                                            <button
                                                type="button"
                                                role="switch"
                                                class="mh-switch"
                                                class:mh-switch--on=move || hidden_val.get() == Some(true)
                                                aria-checked=move || match hidden_val.get() {
                                                    Some(true) => "true",
                                                    Some(false) => "false",
                                                    None => "mixed",
                                                }
                                                aria-label="Suggest Less"
                                                on:click=move |_| {
                                                    let next = hidden_val.get_untracked() != Some(true);
                                                    hidden_val.set(Some(next));
                                                    hidden_dirty.set(true);
                                                }
                                            >
                                                <span class="mh-switch-thumb" aria-hidden="true"></span>
                                            </button>
                                        </div>
                                    </div>

                                    {(!multi).then(|| {
                                        let dur = first.duration_ms.map(format_duration_ms).unwrap_or_else(|| "Unknown".to_string());
                                        let added = first.added_at.as_deref().map(added_day).unwrap_or_else(|| "Unknown".to_string());
                                        let last_played = first.last_played_at.as_deref().map(fmt_relative_time).unwrap_or_else(|| "Never".to_string());
                                        let source_id = first.video_id.clone().unwrap_or_else(|| "None".to_string());
                                        view! {
                                            <>
                                                <dl class="af-v2-facts mu-info-facts">
                                                    <div class="af-v2-fact">
                                                        <dt>"Duration"</dt>
                                                        <dd>{dur}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt>"Plays"</dt>
                                                        <dd>{first.play_count.to_string()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt>"Added"</dt>
                                                        <dd>{added}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt>"Last Played"</dt>
                                                        <dd>{last_played}</dd>
                                                    </div>
                                                </dl>
                                                <details class="mu-tech-details">
                                                    <summary class="mu-tech-summary">
                                                        <Icon name=IconName::ChevronRight class="af-icon--sm mu-tech-chev" />
                                                        <span>"Technical Details"</span>
                                                    </summary>
                                                    <dl class="af-v2-facts mu-info-facts mu-tech-facts">
                                                        <div class="af-v2-fact">
                                                            <dt>"Source ID"</dt>
                                                            <dd class="mu-mono">{source_id}</dd>
                                                        </div>
                                                        <div class="af-v2-fact">
                                                            <dt>"Track Ref"</dt>
                                                            <dd class="mu-mono">{first.track_ref.clone()}</dd>
                                                        </div>
                                                    </dl>
                                                </details>
                                            </>
                                        }
                                    })}
                                </div>

                                <div class="mh-dialog-foot">
                                    {move || {
                                        let p = progress_text.get();
                                        (!p.is_empty()).then(|| view! {
                                            <span class="mu-info-progress">{p}</span>
                                        })
                                    }}
                                    <button
                                        type="button"
                                        class="af-v2-btn"
                                        disabled=move || saving.get()
                                        on:click=move |_| close()
                                    >
                                        "Cancel"
                                    </button>
                                    <button
                                        type="submit"
                                        class="af-v2-btn-primary"
                                        disabled=move || saving.get() || !edited()
                                    >
                                        {move || if saving.get() { "Saving…" } else { "Save Changes" }}
                                    </button>
                                </div>
                            </form>
                        }
                    }}
                </div>
            </div>
        </Show>
    }
}

/// Dialog for replacing an unavailable song's YouTube source (`POST /tracks/{ref}/replace`)
/// while preserving plays, ratings, favorites, Get Info overrides, and playlist positions.
#[component]
pub fn FindReplacementModal(
    track: RwSignal<Option<MusicTrack>>,
    on_replaced: Callback<MusicTrack>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);

    let search_q = RwSignal::new(String::new());
    let manual_input = RwSignal::new(String::new());
    let results = RwSignal::new(None::<Result<Vec<MusicTrack>, String>>);
    let searching = RwSignal::new(false);
    let replacing_vid = RwSignal::new(None::<String>);
    let err_msg = RwSignal::new(None::<String>);
    let search_seq = StoredValue::new(0u64);

    let run_search = move |query: String| {
        let seq = search_seq
            .try_update_value(|n| {
                *n = n.wrapping_add(1);
                *n
            })
            .unwrap_or(1);
        let trimmed = query.trim().to_string();
        if trimmed.is_empty() {
            searching.set(false);
            results.set(Some(Ok(Vec::new())));
            return;
        }
        searching.set(true);
        err_msg.set(None);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/search?q={}&type=songs",
                encode_uri_component(&trimmed)
            );
            let res = api_get::<MusicSearchResponse>(&url)
                .await
                .map(|r| r.songs)
                .map_err(|e| e.message);
            if search_seq.try_get_value() != Some(seq) {
                return;
            }
            let _ = searching.try_set(false);
            let _ = results.try_set(Some(res));
        });
    };

    Effect::new(move |_| {
        if let Some(t) = track.get() {
            let q = format!("{} {}", t.title, t.artist_display());
            search_q.set(q.clone());
            manual_input.set(String::new());
            err_msg.set(None);
            replacing_vid.set(None);
            run_search(q);
        } else {
            let _ = search_seq.try_update_value(|n| *n = n.wrapping_add(1));
            searching.set(false);
        }
    });

    let close = move || {
        if replacing_vid.get_untracked().is_none() {
            track.set(None);
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape"
            && track.with_untracked(Option::is_some)
            && replacing_vid.get_untracked().is_none()
        {
            track.set(None);
        }
    });
    on_cleanup(move || esc_handle.remove());

    let apply_replacement = move |video_id: String| {
        let Some(target) = track.get_untracked() else {
            return;
        };
        if !is_valid_yt_video_id(&video_id) {
            err_msg.set(Some(
                "Enter a valid 11-character YouTube video ID or YouTube Music link.".to_string(),
            ));
            return;
        }
        replacing_vid.set(Some(video_id.clone()));
        err_msg.set(None);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/tracks/{}/replace",
                encode_uri_component(&target.track_ref)
            );
            match api_post::<MusicTrackReplaceRequest, MusicTrack>(
                &url,
                &MusicTrackReplaceRequest { video_id },
            )
            .await
            {
                Ok(updated) => {
                    let _ = replacing_vid.try_set(None);
                    app.show_toast("ok", "Song replaced and restored.");
                    let _ = on_replaced.try_run(updated);
                    let _ = track.try_set(None);
                }
                Err(e) => {
                    let _ = replacing_vid.try_set(None);
                    let _ = err_msg.try_set(Some(e.message));
                }
            }
        });
    };

    view! {
        <Show when=move || track.with(Option::is_some)>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev| {
                    if backdrop_pressed.get_value() && ev.target() == ev.current_target() {
                        close();
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mh-modal mu-dlg mu-replace-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-replace-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    {move || {
                        let Some(target) = track.get() else {
                            return ().into_any();
                        };
                        let orig_dur = target.duration_ms;

                        view! {
                            <div class="mh-dialog-head">
                                <div class="mh-dialog-head-copy">
                                    <h2 id="mu-replace-title" class="mh-dialog-title">
                                        "Find Replacement"
                                    </h2>
                                    <p class="mh-dialog-sub">
                                        {format!(
                                            "{} · {} · Keeps plays, ratings, favorites, and playlist positions.",
                                            target.title,
                                            target.artist_display()
                                        )}
                                    </p>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn"
                                    data-variant="ghost"
                                    aria-label="Close Find Replacement"
                                    on:click=move |_| close()
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </div>

                            <div class="mh-dialog-body">
                                {move || err_msg.get().map(|e| view! {
                                    <Callout tone="bad" title="Replacement failed" body=e />
                                })}

                                <form
                                    class="mu-replace-search"
                                    on:submit=move |ev| {
                                        ev.prevent_default();
                                        run_search(search_q.get_untracked());
                                    }
                                >
                                    <input
                                        type="search"
                                        class="af-v2-input"
                                        placeholder="Search YouTube Music for a matching song…"
                                        aria-label="Search replacement songs"
                                        prop:value=move || search_q.get()
                                        on:input=move |ev| search_q.set(event_target_value(&ev))
                                    />
                                    <button
                                        type="submit"
                                        class="af-v2-btn-primary"
                                        disabled=move || searching.get()
                                    >
                                        <Icon name=IconName::Search class="af-icon--sm" />
                                        <span>"Search"</span>
                                    </button>
                                </form>

                                <div class="mu-replace-results">
                                    {move || {
                                        if searching.get() {
                                            return view! {
                                                <MusicLoading kind=MusicLoadingKind::Rows />
                                            }.into_any();
                                        }
                                        match results.get() {
                                            None => ().into_any(),
                                            Some(Err(msg)) => view! {
                                                <Callout tone="bad" title="Search failed" body=msg />
                                            }.into_any(),
                                            Some(Ok(list)) if list.is_empty() => view! {
                                                <p class="mu-subtitle">
                                                    "No matching songs found. Try a different query or paste a YouTube link below."
                                                </p>
                                            }.into_any(),
                                            Some(Ok(list)) => view! {
                                                <div class="mu-replace-list">
                                                    {list.into_iter().filter(|c| !c.state.unavailable).take(12).map(|cand| {
                                                        let cand_vid = cand
                                                            .video_id
                                                            .clone()
                                                            .or_else(|| cand.track_ref.strip_prefix("yt:").map(str::to_string));
                                                        let dur_text = cand
                                                            .duration_ms
                                                            .map(format_duration_ms)
                                                            .unwrap_or_default();
                                                        let length_note = match (orig_dur, cand.duration_ms) {
                                                            (Some(a), Some(b)) => {
                                                                let diff_s = (a.abs_diff(b) + 500) / 1000;
                                                                if diff_s <= 3 {
                                                                    Some("same length".to_string())
                                                                } else {
                                                                    Some(format!("{diff_s} s {}", if b > a { "longer" } else { "shorter" }))
                                                                }
                                                            }
                                                            _ => None,
                                                        };
                                                        let cand_play = cand.clone();
                                                        let vid_for_apply = cand_vid.clone();
                                                        let vid_for_busy = cand_vid.clone();
                                                        view! {
                                                            <div class="mu-replace-row">
                                                                <MusicArtwork
                                                                    art=cand.art.clone()
                                                                    alt=cand.title.clone()
                                                                    size=40
                                                                    thumb=true
                                                                />
                                                                <div class="mu-replace-meta">
                                                                    <div class="mu-replace-title-line">
                                                                        <span class="mu-track-title">{cand.title.clone()}</span>
                                                                        {cand.explicit.then(|| view! { <ExplicitBadge /> })}
                                                                    </div>
                                                                    <div class="mu-card-sub">
                                                                        {[
                                                                            Some(cand.artist_display()),
                                                                            Some(cand.album.as_ref().map_or_else(|| "Single".to_string(), |a| a.name.clone())),
                                                                            (!dur_text.is_empty()).then(|| dur_text.clone()),
                                                                            length_note,
                                                                        ]
                                                                            .into_iter()
                                                                            .flatten()
                                                                            .collect::<Vec<_>>()
                                                                            .join(" · ")}
                                                                    </div>
                                                                </div>
                                                                <div class="mu-replace-actions">
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-icon-btn"
                                                                        data-variant="ghost"
                                                                        aria-label=format!("Preview {}", cand.title)
                                                                        on:click=move |_| {
                                                                            if let Some(m) = music {
                                                                                m.play_now(vec![cand_play.clone()], 0, "replace-preview");
                                                                            }
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::Play class="af-icon--sm" />
                                                                    </button>
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn"
                                                                        data-tone="accent"
                                                                        disabled=move || {
                                                                            vid_for_busy.is_none() || replacing_vid.with(Option::is_some)
                                                                        }
                                                                        on:click=move |_| {
                                                                            if let Some(v) = vid_for_apply.clone() {
                                                                                apply_replacement(v);
                                                                            }
                                                                        }
                                                                    >
                                                                        {move || {
                                                                            if replacing_vid.get().as_deref() == cand_vid.as_deref()
                                                                                && cand_vid.is_some()
                                                                            {
                                                                                "Replacing…"
                                                                            } else {
                                                                                "Use This"
                                                                            }
                                                                        }}
                                                                    </button>
                                                                </div>
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            }.into_any(),
                                        }
                                    }}
                                </div>

                                <div class="mu-replace-manual">
                                    <span class="mu-field-label">
                                        <span>"Or paste a YouTube / YouTube Music link or 11-character ID"</span>
                                    </span>
                                    <form
                                        class="mu-replace-search"
                                        on:submit=move |ev| {
                                            ev.prevent_default();
                                            let raw = manual_input.get_untracked();
                                            match extract_youtube_video_id(&raw) {
                                                Some(vid) => apply_replacement(vid),
                                                None => err_msg.set(Some(
                                                    "Could not find a valid 11-character YouTube video ID in that link.".to_string()
                                                )),
                                            }
                                        }
                                    >
                                        <input
                                            type="text"
                                            class="af-v2-input"
                                            placeholder="https://music.youtube.com/watch?v=... or dQw4w9WgXcQ"
                                            prop:value=move || manual_input.get()
                                            on:input=move |ev| manual_input.set(event_target_value(&ev))
                                        />
                                        <button
                                            type="submit"
                                            class="af-v2-btn"
                                            disabled=move || {
                                                manual_input.with(|s| s.trim().is_empty())
                                                    || replacing_vid.with(Option::is_some)
                                            }
                                        >
                                            "Replace"
                                        </button>
                                    </form>
                                </div>
                            </div>

                            <div class="mh-dialog-foot">
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    on:click=move |_| close()
                                >
                                    "Close"
                                </button>
                            </div>
                        }.into_any()
                    }}
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{MusicAlbumRef, MusicArtistRef, MusicTrackState};

    #[allow(clippy::too_many_arguments)]
    fn sample_track(
        id: &str,
        title: &str,
        artist: &str,
        album: &str,
        genre: &str,
        year: u16,
        rating: Option<u8>,
        fav: bool,
    ) -> MusicTrack {
        MusicTrack {
            track_ref: id.to_string(),
            title: title.to_string(),
            artists: vec![MusicArtistRef {
                id: None,
                name: artist.to_string(),
            }],
            album: Some(MusicAlbumRef {
                id: None,
                name: album.to_string(),
            }),
            genre: Some(genre.to_string()),
            year: Some(year),
            disc_no: Some(1),
            track_no: Some(1),
            state: MusicTrackState {
                in_library: true,
                favorite: fav,
                rating,
                hidden: false,
                unavailable: false,
            },
            ..Default::default()
        }
    }

    #[test]
    fn multi_info_summary_detects_shared_and_mixed_fields() {
        let a = sample_track(
            "trk_0001",
            "One",
            "The Midnight Signal",
            "Atlas",
            "Synthwave",
            2026,
            Some(5),
            true,
        );
        let b = sample_track(
            "trk_0002",
            "Two",
            "The Midnight Signal",
            "Atlas",
            "Electronic",
            2026,
            Some(4),
            false,
        );

        let s = compute_multi_info_fields(&[a, b]);
        assert!(s.title_mixed);
        assert!(!s.artist_mixed);
        assert_eq!(s.artist.as_deref(), Some("The Midnight Signal"));
        assert!(!s.album_mixed);
        assert_eq!(s.album.as_deref(), Some("Atlas"));
        assert!(s.genre_mixed);
        assert!(!s.year_mixed);
        assert_eq!(s.year.as_deref(), Some("2026"));
        assert_eq!(s.favorite, None);
        assert_eq!(s.rating, None);
        assert_eq!(s.hidden, Some(false));
    }

    #[test]
    fn wire_patch_omits_untouched_and_serializes_explicit_null_clear() {
        let patch = TrackInfoWirePatch {
            genre: Some(Some("Ambient".to_string())),
            composer: Some(None),
            ..Default::default()
        };
        let val = serde_json::to_value(&patch).expect("serialize patch");
        assert!(val.get("title").is_none());
        assert!(val.get("artist").is_none());
        assert_eq!(val["genre"], "Ambient");
        assert!(val.get("composer").is_some());
        assert!(val["composer"].is_null());
    }

    #[test]
    fn extract_youtube_video_id_handles_raw_and_urls() {
        assert_eq!(
            extract_youtube_video_id("dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_youtube_video_id("yt:mdmAtv00001").as_deref(),
            Some("mdmAtv00001")
        );
        assert_eq!(
            extract_youtube_video_id("https://music.youtube.com/watch?v=mdmAtv00001&list=PL123")
                .as_deref(),
            Some("mdmAtv00001")
        );
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/dQw4w9WgXcQ?t=42").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_youtube_video_id("https://evil.example/watch?v=dQw4w9WgXcQ"),
            None
        );
        assert_eq!(extract_youtube_video_id("not-valid"), None);
    }
}
