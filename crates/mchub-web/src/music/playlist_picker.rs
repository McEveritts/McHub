//! Unified app-wide Add-to-Playlist modal sheet (`<MusicAddToPlaylistSheet/>`).
//!
//! Mounted once inside `<MusicPlayerHost/>` above `<NowPlayingSheet/>` (z-index 99) and
//! driven by `MusicUiContext::add_to_playlist`. Works from every Music page, TrackMenu,
//! Album/Playlist menus, Now Playing, and inside Listen Together rooms.

use std::collections::HashSet;

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicCreatePlaylistRequest, MusicPlaylistAddItemsRequest, MusicPlaylistItem, MusicPlaylistKind,
    MusicPlaylistPage, MusicPlaylistSummary, MusicTrack,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_delete, api_get, api_post, encode_uri_component, ApiErr};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    close_music_sheet_history, open_music_sheet_history, MusicArtwork, MusicArtworkShape,
};
use crate::music::credits::{
    active_html_element, focus_first_in, restore_focus, trap_dialog_focus,
};
use crate::music::state::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind};
use crate::AppContext;

/// LocalStorage key remembering the most recently used playlist for top-of-list placement.
pub const LAST_PLAYLIST_STORAGE_KEY: &str = "mchub.music.last_playlist_id";

/// Maximum tracks sent per `POST /api/hub/music/playlists/{id}/items` request.
const ADD_BATCH_MAX: usize = 500;

/// Maximum item ids sent per `POST /api/hub/music/playlists/{id}/items/remove` request.
const REMOVE_BATCH_MAX: usize = 500;

/// Maximum automatic retries when the server responds 503 `music_too_many_new_songs`
/// while incrementally minting unseen songs for a single block.
const MAX_NEW_SONG_BLOCK_RETRIES: usize = 10;

const CODE_TOO_MANY_NEW_SONGS: &str = "music_too_many_new_songs";

#[derive(Clone, Debug, serde::Serialize)]
struct BulkRemovePlaylistItemsRequest {
    item_ids: Vec<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct BulkRemovePlaylistItemsResponse {
    removed: usize,
    revision: i64,
}

/// Returns true when the server paused a bulk playlist request after minting its
/// per-request budget of brand-new songs, so re-sending the exact same block continues.
pub fn is_too_many_new_songs_err(err: &ApiErr) -> bool {
    err.status == 503 && err.code == CODE_TOO_MANY_NEW_SONGS
}

/// Formats a partial-failure message for multi-block playlist additions.
pub fn format_partial_add_error(added_so_far: usize, total: usize, err_msg: &str) -> String {
    if added_so_far > 0 {
        format!(
            "Added {added_so_far} of {total} {} before an error occurred: {err_msg}",
            if total == 1 { "song" } else { "songs" }
        )
    } else {
        err_msg.to_string()
    }
}

/// Maximum pagination hops when scanning an existing playlist (10 × 1,000 = 10,000 item cap).
const MAX_PLAYLIST_SCAN_PAGES: usize = 10;

/// Duration (ms) for the "Added to <name>" Undo toast (pauses on hover/focus in `AppContext`).
const UNDO_TOAST_DURATION_MS: u32 = 8_000;

const FAVORITES_PLAYLIST_ID: &str = "favorites";

#[derive(Clone, Debug, PartialEq, Eq)]
enum PickerLoadState {
    Idle,
    Loading,
    Ready(Vec<MusicPlaylistSummary>),
    Error(String),
}

#[derive(Clone, Debug)]
struct DuplicatePrompt {
    playlist: MusicPlaylistSummary,
    existing_item_ids: HashSet<String>,
    existing_track_refs: HashSet<String>,
    count: usize,
}

#[derive(Clone, Debug)]
struct PendingAddRetry {
    playlist: MusicPlaylistSummary,
    remaining_refs: Vec<String>,
    all_incoming_refs: Vec<String>,
    added_so_far: usize,
    before_item_ids: HashSet<String>,
    before_track_refs: HashSet<String>,
    last_page: Option<MusicPlaylistPage>,
}

/// Filters playlists to those the user may add songs to, placing the last used playlist first.
pub fn filter_and_sort_editable_playlists(
    list: Vec<MusicPlaylistSummary>,
    last_used_id: Option<&str>,
) -> Vec<MusicPlaylistSummary> {
    let mut editable: Vec<MusicPlaylistSummary> = list
        .into_iter()
        .filter(|p| {
            p.id == FAVORITES_PLAYLIST_ID || (p.kind == MusicPlaylistKind::User && p.can_edit)
        })
        .collect();
    if let Some(last_id) = last_used_id.filter(|s| !s.is_empty()) {
        if let Some(pos) = editable.iter().position(|p| p.id == last_id) {
            if pos > 0 {
                let item = editable.remove(pos);
                editable.insert(0, item);
            }
        }
    }
    editable
}

/// Returns true when `incoming_refs` is non-empty and every song is already present in `existing`.
pub fn all_tracks_already_present(
    existing_refs: &HashSet<String>,
    incoming_refs: &[String],
) -> bool {
    !incoming_refs.is_empty() && incoming_refs.iter().all(|r| existing_refs.contains(r))
}

/// Computes the exact newly added playlist item IDs so Undo removes only what was just added.
pub fn diff_added_item_ids(
    before_item_ids: &HashSet<String>,
    before_track_refs: &HashSet<String>,
    after_items: &[MusicPlaylistItem],
    incoming_refs: &[String],
    my_user_id: Option<&str>,
    is_favorites: bool,
) -> Vec<String> {
    if is_favorites {
        let incoming_set: HashSet<&str> = incoming_refs.iter().map(String::as_str).collect();
        after_items
            .iter()
            .filter(|item| {
                incoming_set.contains(item.track.track_ref.as_str())
                    && !before_track_refs.contains(&item.track.track_ref)
            })
            .map(|item| item.item_id.clone())
            .collect()
    } else {
        after_items
            .iter()
            .filter(|item| !before_item_ids.contains(&item.item_id))
            // Someone else may have added songs to a shared playlist meanwhile.
            .filter(|item| match (item.added_by.as_ref(), my_user_id) {
                (Some(adder), Some(me)) => adder.id == me,
                _ => true,
            })
            .map(|item| item.item_id.clone())
            .collect()
    }
}

/// Toast copy shown after tapping a playlist.
pub fn format_added_toast(playlist_title: &str) -> String {
    format!("Added to {playlist_title}")
}

/// Inline warning copy when all selected songs are already in the tapped playlist.
pub fn format_duplicate_prompt(playlist_title: &str, count: usize) -> String {
    if count == 1 {
        format!("This song is already in \"{playlist_title}\".")
    } else {
        format!("All {count} songs are already in \"{playlist_title}\".")
    }
}

/// Dialog subtitle summarizing the queued song or batch count.
pub fn format_picker_subtitle(tracks: &[MusicTrack]) -> String {
    match tracks {
        [] => String::new(),
        [only] => only.title.clone(),
        many => format!("{} songs", many.len()),
    }
}

fn load_last_playlist_id() -> Option<String> {
    web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|s| s.get_item(LAST_PLAYLIST_STORAGE_KEY).ok().flatten())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn save_last_playlist_id(playlist_id: &str) {
    if playlist_id.trim().is_empty() {
        return;
    }
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.set_item(LAST_PLAYLIST_STORAGE_KEY, playlist_id);
    }
}

/// Scans all items of an existing local playlist across pagination cursors.
async fn fetch_all_playlist_items(playlist_id: &str) -> Result<Vec<MusicPlaylistItem>, String> {
    let enc = encode_uri_component(playlist_id);
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PLAYLIST_SCAN_PAGES {
        let url = match &cursor {
            Some(c) => format!(
                "/api/hub/music/playlists/{enc}?limit=1000&cursor={}",
                encode_uri_component(c)
            ),
            None => format!("/api/hub/music/playlists/{enc}?limit=1000"),
        };
        let page = api_get::<MusicPlaylistPage>(&url)
            .await
            .map_err(|e| e.message)?;
        all.extend(page.items);
        match page.next_cursor {
            Some(next) if !next.is_empty() => cursor = Some(next),
            _ => break,
        }
    }
    Ok(all)
}

/// Collects all items after a POST reply (reusing the reply directly when unpaginated).
async fn collect_items_after_add(
    playlist_id: &str,
    mut first_page: MusicPlaylistPage,
) -> (Vec<MusicPlaylistItem>, i64) {
    let rev = first_page.playlist.revision;
    if first_page.next_cursor.is_none() {
        return (first_page.items, rev);
    }
    let enc = encode_uri_component(playlist_id);
    let mut all = std::mem::take(&mut first_page.items);
    let mut cursor = first_page.next_cursor;
    for _ in 0..MAX_PLAYLIST_SCAN_PAGES {
        let Some(c) = cursor.filter(|s| !s.is_empty()) else {
            break;
        };
        let url = format!(
            "/api/hub/music/playlists/{enc}?limit=1000&cursor={}",
            encode_uri_component(&c)
        );
        match api_get::<MusicPlaylistPage>(&url).await {
            Ok(page) => {
                all.extend(page.items);
                cursor = page.next_cursor;
            }
            Err(_) => break,
        }
    }
    (all, rev)
}

/// Captures a stable focus-return target (resolving transient menu items back to their trigger button).
fn capture_stable_trigger() -> Option<web_sys::HtmlElement> {
    let active = active_html_element()?;
    if let Ok(Some(menu_wrap)) = active.closest("[data-mu-track-menu], .mu-np-menu-anchor") {
        if let Ok(Some(btn)) = menu_wrap.query_selector("button[aria-haspopup='menu']") {
            if let Ok(html) = btn.dyn_into::<web_sys::HtmlElement>() {
                return Some(html);
            }
        }
    }
    Some(active)
}

/// Zero-prop unified Add-to-Playlist modal sheet mounted once inside `<MusicPlayerHost/>`.
#[component]
pub fn MusicAddToPlaylistSheet() -> impl IntoView {
    let Some(music) = music_ctx() else {
        return ().into_any();
    };
    let app = use_context::<AppContext>();

    let picker_state = RwSignal::new(PickerLoadState::Idle);
    let last_used_id = RwSignal::new(None::<String>);
    let adding_id = RwSignal::new(None::<String>);
    let duplicate_prompt = RwSignal::new(None::<DuplicatePrompt>);
    let pending_retry = RwSignal::new(None::<PendingAddRetry>);
    let new_form_open = RwSignal::new(false);
    let new_title = RwSignal::new(String::new());
    let creating_new = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);

    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let new_input_ref = NodeRef::<leptos::html::Input>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let sheet_history_id = StoredValue::new(None::<u64>);
    let backdrop_pressed = StoredValue::new(false);
    let open_seq = StoredValue::new(0u64);

    let open = Memo::new(move |_| {
        music
            .add_to_playlist
            .with(|slot| slot.as_ref().is_some_and(|v| !v.is_empty()))
    });

    let is_busy = Memo::new(move |_| adding_id.with(Option::is_some) || creating_new.get());

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            let id = open_music_sheet_history(move |navigating_away| {
                let _ = sheet_history_id.try_set_value(None);
                if navigating_away {
                    let _ = trigger_el.try_set_value(None);
                }
                let _ = music.add_to_playlist.try_set(None);
            });
            let _ = sheet_history_id.try_set_value(id);
            trigger_el.set_value(capture_stable_trigger());
            err_msg.set(None);
            duplicate_prompt.set(None);
            pending_retry.set(None);
            adding_id.set(None);
            creating_new.set(false);
            new_title.set(String::new());
            new_form_open.set(false);
            let saved_last = load_last_playlist_id();
            last_used_id.set(saved_last.clone());
            picker_state.set(PickerLoadState::Loading);

            let seq = open_seq
                .try_update_value(|n| {
                    *n = n.wrapping_add(1);
                    *n
                })
                .unwrap_or(1);

            spawn_local(async move {
                match api_get::<Vec<MusicPlaylistSummary>>("/api/hub/music/playlists").await {
                    Ok(list) => {
                        if open_seq.try_get_value() != Some(seq) {
                            return;
                        }
                        let sorted =
                            filter_and_sort_editable_playlists(list, saved_last.as_deref());
                        if sorted.is_empty() {
                            let _ = new_form_open.try_set(true);
                        }
                        let _ = picker_state.try_set(PickerLoadState::Ready(sorted));
                    }
                    Err(err) => {
                        if open_seq.try_get_value() != Some(seq) {
                            return;
                        }
                        let _ = picker_state.try_set(PickerLoadState::Error(err.message));
                    }
                }
            });

            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open.try_get_untracked().unwrap_or(false) {
                    if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                        focus_first_in(el.as_ref());
                    }
                }
            });
        } else if !is_open && prev == Some(true) {
            if let Some(id) = sheet_history_id.try_get_value().flatten() {
                let _ = sheet_history_id.try_set_value(None);
                close_music_sheet_history(id);
            }
            let _ = open_seq.try_update_value(|n| *n = n.wrapping_add(1));
            restore_focus(trigger_el);
        }
        is_open
    });

    on_cleanup(move || {
        if let Some(id) = sheet_history_id.try_get_value().flatten() {
            let _ = sheet_history_id.try_set_value(None);
            close_music_sheet_history(id);
        }
    });

    let close = move || {
        if !is_busy.get_untracked() {
            music.add_to_playlist.set(None);
        }
    };

    let run_add_chunks =
        move |pl: MusicPlaylistSummary,
              remaining_refs: Vec<String>,
              all_incoming_refs: Vec<String>,
              added_so_far: usize,
              before_item_ids: HashSet<String>,
              before_track_refs: HashSet<String>,
              initial_last_page: Option<MusicPlaylistPage>| {
            let pid = pl.id.clone();
            let pname = pl.title.clone();
            let is_fav = pid == FAVORITES_PLAYLIST_ID;
            let total_count = all_incoming_refs
                .len()
                .max(added_so_far + remaining_refs.len());
            let _ = adding_id.try_set(Some(pid.clone()));
            let _ = duplicate_prompt.try_set(None);
            let _ = pending_retry.try_set(None);
            let _ = err_msg.try_set(None);

            spawn_local(async move {
                let url = format!(
                    "/api/hub/music/playlists/{}/items",
                    encode_uri_component(&pid)
                );
                let mut last_page = initial_last_page;
                let mut offset = 0usize;
                while offset < remaining_refs.len() {
                    let end = (offset + ADD_BATCH_MAX).min(remaining_refs.len());
                    let chunk = remaining_refs[offset..end].to_vec();
                    let body = MusicPlaylistAddItemsRequest { track_refs: chunk };
                    let mut retries = 0usize;
                    loop {
                        match api_post::<MusicPlaylistAddItemsRequest, MusicPlaylistPage>(
                            &url, &body,
                        )
                        .await
                        {
                            Ok(page) => {
                                last_page = Some(page);
                                offset = end;
                                break;
                            }
                            Err(err)
                                if is_too_many_new_songs_err(&err)
                                    && retries < MAX_NEW_SONG_BLOCK_RETRIES =>
                            {
                                retries += 1;
                                continue;
                            }
                            Err(err) => {
                                let added_now = added_so_far + offset;
                                if let Some(ref p) = last_page {
                                    let _ = music
                                        .playlist_revision
                                        .try_set(Some((pid.clone(), p.playlist.revision)));
                                }
                                let msg =
                                    format_partial_add_error(added_now, total_count, &err.message);
                                let _ = pending_retry.try_set(Some(PendingAddRetry {
                                    playlist: pl,
                                    remaining_refs: remaining_refs[offset..].to_vec(),
                                    all_incoming_refs,
                                    added_so_far: added_now,
                                    before_item_ids,
                                    before_track_refs,
                                    last_page,
                                }));
                                let _ = adding_id.try_set(None);
                                let _ = err_msg.try_set(Some(msg));
                                return;
                            }
                        }
                    }
                }

                let Some(final_page) = last_page else {
                    let _ = adding_id.try_set(None);
                    return;
                };

                let (after_items, final_rev) = collect_items_after_add(&pid, final_page).await;
                let added_ids = diff_added_item_ids(
                    &before_item_ids,
                    &before_track_refs,
                    &after_items,
                    &all_incoming_refs,
                    music.current_user_id().as_deref(),
                    is_fav,
                );

                save_last_playlist_id(&pid);
                let _ = last_used_id.try_set(Some(pid.clone()));
                let _ = music
                    .playlist_revision
                    .try_set(Some((pid.clone(), final_rev)));
                let _ = adding_id.try_set(None);
                let _ = pending_retry.try_set(None);
                let _ = music.add_to_playlist.try_set(None);

                if let Some(a) = app {
                    let toast_msg = format_added_toast(&pname);
                    if added_ids.is_empty() {
                        a.show_toast("ok", toast_msg);
                    } else {
                        let pid_u = pid;
                        let pname_u = pname;
                        let undone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let on_undo = Callback::new(move |()| {
                            if undone.swap(true, std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            a.dismiss_toast();
                            let pid_del = pid_u.clone();
                            let pname_del = pname_u.clone();
                            let ids_del = added_ids.clone();
                            spawn_local(async move {
                                let remove_url = format!(
                                    "/api/hub/music/playlists/{}/items/remove",
                                    encode_uri_component(&pid_del),
                                );
                                let mut removed = 0usize;
                                let mut last_rev: Option<i64> = None;
                                for chunk in ids_del.chunks(REMOVE_BATCH_MAX) {
                                    let req = BulkRemovePlaylistItemsRequest {
                                        item_ids: chunk.to_vec(),
                                    };
                                    match api_post::<
                                        BulkRemovePlaylistItemsRequest,
                                        BulkRemovePlaylistItemsResponse,
                                    >(&remove_url, &req)
                                    .await
                                    {
                                        Ok(resp) => {
                                            removed += resp.removed;
                                            last_rev = Some(resp.revision);
                                        }
                                        Err(_) => break,
                                    }
                                }
                                if let Some(rev) = last_rev {
                                    let _ = music.playlist_revision.try_set(Some((pid_del, rev)));
                                }
                                if removed > 0 {
                                    a.show_toast("ok", format!("Removed from {pname_del}"));
                                } else {
                                    a.show_toast("bad", "Could not undo adding to playlist.");
                                }
                            });
                        });
                        a.show_toast_with_action(
                            "ok",
                            toast_msg,
                            "Undo",
                            on_undo,
                            UNDO_TOAST_DURATION_MS,
                        );
                    }
                }
            });
        };

    let commit_add = move |pl: MusicPlaylistSummary,
                           incoming_refs: Vec<String>,
                           before_item_ids: HashSet<String>,
                           before_track_refs: HashSet<String>| {
        let all = incoming_refs.clone();
        run_add_chunks(
            pl,
            incoming_refs,
            all,
            0,
            before_item_ids,
            before_track_refs,
            None,
        );
    };

    let on_retry_pending = move || {
        if is_busy.get_untracked() {
            return;
        }
        let Some(p) = pending_retry.get_untracked() else {
            return;
        };
        run_add_chunks(
            p.playlist,
            p.remaining_refs,
            p.all_incoming_refs,
            p.added_so_far,
            p.before_item_ids,
            p.before_track_refs,
            p.last_page,
        );
    };

    let on_pick_playlist = move |pl: MusicPlaylistSummary| {
        if is_busy.get_untracked() {
            return;
        }
        let incoming_refs: Vec<String> = music.add_to_playlist.with_untracked(|slot| {
            slot.as_ref()
                .map(|list| list.iter().map(|t| t.track_ref.clone()).collect())
                .unwrap_or_default()
        });
        if incoming_refs.is_empty() {
            return;
        }

        if pl.track_count == 0 {
            commit_add(pl, incoming_refs, HashSet::new(), HashSet::new());
            return;
        }

        let pid = pl.id.clone();
        let req_open_seq = open_seq.try_get_value();
        adding_id.set(Some(pid.clone()));
        duplicate_prompt.set(None);
        err_msg.set(None);

        spawn_local(async move {
            let res = fetch_all_playlist_items(&pid).await;
            if open_seq.try_get_value() != req_open_seq
                || !open.try_get_untracked().unwrap_or(false)
            {
                return;
            }
            match res {
                Ok(existing_items) => {
                    let existing_item_ids: HashSet<String> =
                        existing_items.iter().map(|i| i.item_id.clone()).collect();
                    let existing_track_refs: HashSet<String> = existing_items
                        .iter()
                        .map(|i| i.track.track_ref.clone())
                        .collect();

                    if all_tracks_already_present(&existing_track_refs, &incoming_refs) {
                        let _ = adding_id.try_set(None);
                        let _ = duplicate_prompt.try_set(Some(DuplicatePrompt {
                            playlist: pl,
                            existing_item_ids,
                            existing_track_refs,
                            count: incoming_refs.len(),
                        }));
                    } else {
                        commit_add(pl, incoming_refs, existing_item_ids, existing_track_refs);
                    }
                }
                Err(msg) => {
                    let _ = adding_id.try_set(None);
                    let _ = err_msg.try_set(Some(msg));
                }
            }
        });
    };

    let on_add_anyway = move || {
        let Some(dup) = duplicate_prompt.get_untracked() else {
            return;
        };
        let incoming_refs: Vec<String> = music.add_to_playlist.with_untracked(|slot| {
            slot.as_ref()
                .map(|list| list.iter().map(|t| t.track_ref.clone()).collect())
                .unwrap_or_default()
        });
        if incoming_refs.is_empty() {
            return;
        }
        commit_add(
            dup.playlist,
            incoming_refs,
            dup.existing_item_ids,
            dup.existing_track_refs,
        );
    };

    let create_and_add = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if is_busy.get_untracked() {
            return;
        }
        let clean = new_title.get_untracked().trim().to_string();
        if clean.is_empty() {
            return;
        }
        let incoming_refs: Vec<String> = music.add_to_playlist.with_untracked(|slot| {
            slot.as_ref()
                .map(|list| list.iter().map(|t| t.track_ref.clone()).collect())
                .unwrap_or_default()
        });
        if incoming_refs.is_empty() {
            return;
        }

        creating_new.set(true);
        duplicate_prompt.set(None);
        pending_retry.set(None);
        err_msg.set(None);

        spawn_local(async move {
            let total_incoming = incoming_refs.len();
            let all_refs = incoming_refs.clone();
            let (first_batch, rest) = if incoming_refs.len() > ADD_BATCH_MAX {
                (
                    incoming_refs[..ADD_BATCH_MAX].to_vec(),
                    incoming_refs[ADD_BATCH_MAX..].to_vec(),
                )
            } else {
                (incoming_refs, Vec::new())
            };

            let req = MusicCreatePlaylistRequest {
                title: clean,
                description: String::new(),
                kind: MusicPlaylistKind::User,
                folder_id: None,
                collaborative: false,
                rules: None,
                track_refs: first_batch.clone(),
            };

            let mut create_retries = 0usize;
            let create_res = loop {
                match api_post::<MusicCreatePlaylistRequest, MusicPlaylistSummary>(
                    "/api/hub/music/playlists",
                    &req,
                )
                .await
                {
                    Ok(created) => break Ok(created),
                    Err(err)
                        if is_too_many_new_songs_err(&err)
                            && create_retries < MAX_NEW_SONG_BLOCK_RETRIES =>
                    {
                        create_retries += 1;
                        continue;
                    }
                    Err(err) => break Err(err),
                }
            };

            match create_res {
                Ok(created) => {
                    let mut final_rev = created.revision;
                    let mut added_count = first_batch.len();
                    let mut last_page: Option<MusicPlaylistPage> = None;
                    if !rest.is_empty() {
                        let url = format!(
                            "/api/hub/music/playlists/{}/items",
                            encode_uri_component(&created.id)
                        );
                        let mut offset = 0usize;
                        while offset < rest.len() {
                            let end = (offset + ADD_BATCH_MAX).min(rest.len());
                            let body = MusicPlaylistAddItemsRequest {
                                track_refs: rest[offset..end].to_vec(),
                            };
                            let mut chunk_retries = 0usize;
                            loop {
                                match api_post::<MusicPlaylistAddItemsRequest, MusicPlaylistPage>(
                                    &url, &body,
                                )
                                .await
                                {
                                    Ok(page) => {
                                        final_rev = page.playlist.revision;
                                        added_count += end - offset;
                                        last_page = Some(page);
                                        offset = end;
                                        break;
                                    }
                                    Err(err)
                                        if is_too_many_new_songs_err(&err)
                                            && chunk_retries < MAX_NEW_SONG_BLOCK_RETRIES =>
                                    {
                                        chunk_retries += 1;
                                        continue;
                                    }
                                    Err(err) => {
                                        save_last_playlist_id(&created.id);
                                        let _ = last_used_id.try_set(Some(created.id.clone()));
                                        let _ = music
                                            .playlist_revision
                                            .try_set(Some((created.id.clone(), final_rev)));
                                        let msg = format_partial_add_error(
                                            added_count,
                                            total_incoming,
                                            &err.message,
                                        );
                                        let _ = pending_retry.try_set(Some(PendingAddRetry {
                                            playlist: created,
                                            remaining_refs: rest[offset..].to_vec(),
                                            all_incoming_refs: all_refs,
                                            added_so_far: added_count,
                                            before_item_ids: HashSet::new(),
                                            before_track_refs: HashSet::new(),
                                            last_page,
                                        }));
                                        let _ = creating_new.try_set(false);
                                        let _ = err_msg.try_set(Some(msg));
                                        return;
                                    }
                                }
                            }
                        }
                    }

                    save_last_playlist_id(&created.id);
                    let _ = last_used_id.try_set(Some(created.id.clone()));
                    let _ = music
                        .playlist_revision
                        .try_set(Some((created.id.clone(), final_rev)));
                    let _ = creating_new.try_set(false);
                    let _ = music.add_to_playlist.try_set(None);

                    if let Some(a) = app {
                        let created_id = created.id;
                        let created_title = created.title;
                        let toast_msg = format_added_toast(&created_title);
                        let undone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let on_undo = Callback::new(move |()| {
                            if undone.swap(true, std::sync::atomic::Ordering::SeqCst) {
                                return;
                            }
                            a.dismiss_toast();
                            let del_id = created_id.clone();
                            let del_title = created_title.clone();
                            spawn_local(async move {
                                let url = format!(
                                    "/api/hub/music/playlists/{}",
                                    encode_uri_component(&del_id)
                                );
                                match api_delete::<serde_json::Value>(&url).await {
                                    Ok(_) => {
                                        let _ = music
                                            .playlist_revision
                                            .try_set(Some((del_id, final_rev.saturating_add(1))));
                                        a.show_toast("ok", format!("Removed playlist {del_title}"));
                                    }
                                    Err(err) => {
                                        a.show_toast("bad", &err.message);
                                    }
                                }
                            });
                        });
                        a.show_toast_with_action(
                            "ok",
                            toast_msg,
                            "Undo",
                            on_undo,
                            UNDO_TOAST_DURATION_MS,
                        );
                    }
                }
                Err(err) => {
                    let _ = creating_new.try_set(false);
                    let _ = err_msg.try_set(Some(err.message));
                }
            }
        });
    };

    let open_new_form = move |_| {
        new_form_open.set(true);
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            if let Some(input) = new_input_ref.try_get_untracked().flatten() {
                let _ = input.focus();
            }
        });
    };

    view! {
        <Show when=move || open.get()>
            <div
                class="mu-sheet-backdrop mu-playlist-picker-backdrop"
                on:pointerdown=move |ev: web_sys::PointerEvent| {
                    backdrop_pressed.set_value(ev.target() == ev.current_target());
                }
                on:click=move |ev: web_sys::MouseEvent| {
                    if ev.target() == ev.current_target() && backdrop_pressed.get_value() {
                        close();
                    }
                    backdrop_pressed.set_value(false);
                }
            >
                <div
                    node_ref=dialog_ref
                    class="mu-sheet-dialog mu-playlist-picker-dialog"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-add-playlist-title"
                    aria-describedby="mu-add-playlist-subtitle"
                    tabindex="-1"
                    on:keydown=move |ev: web_sys::KeyboardEvent| {
                        if ev.key() == "Escape" {
                            ev.prevent_default();
                            ev.stop_propagation();
                            close();
                            return;
                        }
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_dialog_focus(&ev, el.as_ref());
                        }
                    }
                >
                    <header class="mu-sheet-header">
                        <div class="mu-playlist-picker-head-copy">
                            <h2 id="mu-add-playlist-title" class="mu-sheet-title">"Add to Playlist"</h2>
                            <p id="mu-add-playlist-subtitle" class="mu-playlist-picker-sub">
                                {move || {
                                    music.add_to_playlist.with(|slot| {
                                        slot.as_deref()
                                            .map(format_picker_subtitle)
                                            .unwrap_or_default()
                                    })
                                }}
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Add to Playlist"
                            disabled=move || is_busy.get()
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </header>

                    <div class="mu-sheet-body">
                        {move || err_msg.get().map(|msg| {
                            let has_retry = pending_retry.with(Option::is_some);
                            view! {
                                <div class="mu-playlist-dup-prompt mu-playlist-dup-prompt--bad" role="alert">
                                    <p class="mu-playlist-dup-text">{msg}</p>
                                    {has_retry.then(|| view! {
                                        <div class="mu-playlist-dup-actions">
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                data-tone="accent"
                                                disabled=move || is_busy.get()
                                                on:click=move |_| on_retry_pending()
                                            >
                                                "Try Again"
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                data-variant="ghost"
                                                disabled=move || is_busy.get()
                                                on:click=move |_| {
                                                    pending_retry.set(None);
                                                    err_msg.set(None);
                                                }
                                            >
                                                "Dismiss"
                                            </button>
                                        </div>
                                    })}
                                </div>
                            }
                        })}

                        {move || duplicate_prompt.get().map(|dup| {
                            let msg = format_duplicate_prompt(&dup.playlist.title, dup.count);
                            view! {
                                <div class="mu-playlist-dup-prompt" role="status" aria-live="polite">
                                    <p class="mu-playlist-dup-text">{msg}</p>
                                    <div class="mu-playlist-dup-actions">
                                        <button
                                            type="button"
                                            class="af-v2-btn-primary"
                                            disabled=move || is_busy.get()
                                            on:click=move |_| on_add_anyway()
                                        >
                                            "Add anyway"
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            data-variant="ghost"
                                            disabled=move || is_busy.get()
                                            on:click=move |_| duplicate_prompt.set(None)
                                        >
                                            "Cancel"
                                        </button>
                                    </div>
                                </div>
                            }
                        })}

                        {move || match picker_state.get() {
                            PickerLoadState::Idle | PickerLoadState::Loading => view! {
                                <MusicLoading kind=MusicLoadingKind::Rows />
                            }.into_any(),
                            PickerLoadState::Error(msg) => view! {
                                <div class="mu-playlist-picker-failed" role="alert">
                                    <p class="mu-playlist-picker-name">"Could not load your playlists"</p>
                                    <p class="mu-playlist-picker-count">{msg}</p>
                                </div>
                            }.into_any(),
                            PickerLoadState::Ready(list) => {
                                let last_id = last_used_id.get();
                                view! {
                                    <>
                                        <div class="mu-playlist-new-section">
                                            {move || if new_form_open.get() {
                                                view! {
                                                    <form class="mu-playlist-create-row" on:submit=create_and_add>
                                                        <input
                                                            node_ref=new_input_ref
                                                            type="text"
                                                            class="af-v2-input mu-playlist-create-input"
                                                            placeholder="New playlist name…"
                                                            aria-label="New playlist name"
                                                            maxlength="200"
                                                            prop:value=move || new_title.get()
                                                            on:input=move |ev| new_title.set(event_target_value(&ev))
                                                        />
                                                        <button
                                                            type="submit"
                                                            class="af-v2-btn-primary"
                                                            disabled=move || is_busy.get() || new_title.with(|t| t.trim().is_empty())
                                                        >
                                                            <Icon name=IconName::Plus class="af-icon--sm" />
                                                            <span>{move || if creating_new.get() { "Creating…" } else { "Create" }}</span>
                                                        </button>
                                                    </form>
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class="mu-playlist-new-btn"
                                                        disabled=move || is_busy.get()
                                                        on:click=open_new_form
                                                    >
                                                        <span class="mu-playlist-new-icon" aria-hidden="true">
                                                            <Icon name=IconName::Plus />
                                                        </span>
                                                        <span>"New Playlist"</span>
                                                    </button>
                                                }.into_any()
                                            }}
                                        </div>
                                        {if list.is_empty() {
                                            view! {
                                                <p class="mu-playlist-picker-empty">
                                                    "You have no playlists yet."
                                                </p>
                                            }.into_any()
                                        } else {
                                            view! {
                                                <ul class="mu-playlist-picker-list" aria-label="Editable playlists">
                                                    {list
                                                        .into_iter()
                                                        .enumerate()
                                                        .map(|(idx, pl)| {
                                                            let is_last_used = idx == 0
                                                                && last_id.as_deref() == Some(pl.id.as_str());
                                                            let pl_click = pl.clone();
                                                            let pid_cmp = pl.id.clone();
                                                            let is_favorites = pl.kind == MusicPlaylistKind::Favorites;
                                                            // What is in the other playlists only shows when one is picked.
                                                            let has_all = move || {
                                                                is_favorites
                                                                    && music.add_to_playlist.with(|slot| {
                                                                        slot.as_ref().is_some_and(|songs| {
                                                                            songs.iter().all(|t| t.state.favorite)
                                                                        })
                                                                    })
                                                            };
                                                            let count = pl.track_count;
                                                            let ptitle = pl.title.clone();
                                                            let alt_title = ptitle.clone();
                                                            view! {
                                                                <li>
                                                                    <button
                                                                        type="button"
                                                                        class="mu-playlist-picker-row"
                                                                        data-last-used=is_last_used.to_string()
                                                                        disabled=move || is_busy.get()
                                                                        on:click=move |_| on_pick_playlist(pl_click.clone())
                                                                    >
                                                                        <MusicArtwork
                                                                            art=pl.art.clone()
                                                                            tiles=pl.cover_arts.clone()
                                                                            alt=alt_title
                                                                            size=40
                                                                            shape=MusicArtworkShape::Square
                                                                            thumb=true
                                                                        />
                                                                        <span class="mu-playlist-picker-copy">
                                                                            <span class="mu-playlist-picker-title-row">
                                                                                <span class="mu-playlist-picker-name">{ptitle}</span>
                                                                            </span>
                                                                            <span class="mu-playlist-picker-count">
                                                                                {format!(
                                                                                    "{count} {}{}",
                                                                                    if count == 1 { "song" } else { "songs" },
                                                                                    if is_last_used { " · Last used" } else { "" },
                                                                                )}
                                                                            </span>
                                                                        </span>
                                                                        {move || if adding_id.get().as_deref() == Some(pid_cmp.as_str()) {
                                                                            view! { <span class="mu-playlist-picker-count">"Adding…"</span> }.into_any()
                                                                        } else if has_all() {
                                                                            view! {
                                                                                <span class="mu-playlist-picker-count mu-playlist-picker-added">"Added"</span>
                                                                                <Icon name=IconName::Check class="af-icon--sm" />
                                                                            }.into_any()
                                                                        } else {
                                                                            view! { <Icon name=IconName::Plus class="af-icon--sm" /> }.into_any()
                                                                        }}
                                                                    </button>
                                                                </li>
                                                            }
                                                        })
                                                        .collect_view()}
                                                </ul>
                                            }.into_any()
                                        }}
                                    </>
                                }.into_any()
                            }
                        }}
                    </div>
                </div>
            </div>
        </Show>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::MusicPlaylistSource;

    fn sample_playlist(
        id: &str,
        title: &str,
        kind: MusicPlaylistKind,
        can_edit: bool,
    ) -> MusicPlaylistSummary {
        MusicPlaylistSummary {
            id: id.to_string(),
            title: title.to_string(),
            kind,
            source: MusicPlaylistSource::Local,
            can_edit,
            track_count: 3,
            revision: 1,
            ..MusicPlaylistSummary::default()
        }
    }

    fn sample_item(id: &str, track_ref: &str) -> MusicPlaylistItem {
        MusicPlaylistItem {
            item_id: id.to_string(),
            track: MusicTrack {
                track_ref: track_ref.to_string(),
                title: track_ref.to_string(),
                ..MusicTrack::default()
            },
            added_by: None,
            added_at: None,
        }
    }

    #[test]
    fn editable_playlists_keep_favorites_and_editable_user_and_promote_last_used() {
        let input = vec![
            sample_playlist(
                "favorites",
                "Favorites",
                MusicPlaylistKind::Favorites,
                false,
            ),
            sample_playlist("pl_smart", "Top 25", MusicPlaylistKind::Smart, true),
            sample_playlist("pl_readonly", "Shared View", MusicPlaylistKind::User, false),
            sample_playlist("pl_a", "Road Trip", MusicPlaylistKind::User, true),
            sample_playlist("pl_b", "Late Night", MusicPlaylistKind::User, true),
        ];

        let sorted = filter_and_sort_editable_playlists(input, Some("pl_b"));
        let ids: Vec<&str> = sorted.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["pl_b", "favorites", "pl_a"]);
    }

    #[test]
    fn duplicate_detection_requires_all_incoming_tracks_present() {
        let existing: HashSet<String> = ["t1".into(), "t2".into()].into_iter().collect();
        assert!(all_tracks_already_present(&existing, &["t1".into()]));
        assert!(all_tracks_already_present(
            &existing,
            &["t1".into(), "t2".into()]
        ));
        assert!(!all_tracks_already_present(
            &existing,
            &["t1".into(), "t3".into()]
        ));
        assert!(!all_tracks_already_present(&existing, &[]));
    }

    #[test]
    fn diff_added_item_ids_finds_exact_new_rows_for_user_and_favorites() {
        let before_ids: HashSet<String> = ["pli_1".into(), "pli_2".into()].into_iter().collect();
        let before_refs: HashSet<String> = ["t1".into(), "t2".into()].into_iter().collect();
        let after = vec![
            sample_item("pli_1", "t1"),
            sample_item("pli_2", "t2"),
            sample_item("pli_3", "t1"), // duplicate added anyway
            sample_item("pli_4", "t3"),
        ];
        let added = diff_added_item_ids(
            &before_ids,
            &before_refs,
            &after,
            &["t1".into(), "t3".into()],
            Some("me"),
            false,
        );
        assert_eq!(added, vec!["pli_3", "pli_4"]);

        let by = |id: &str, item_id: &str| MusicPlaylistItem {
            added_by: Some(mchub_models::UserSummary {
                id: id.into(),
                username: id.into(),
                display_name: id.into(),
                is_admin: false,
                has_avatar: false,
                avatar_url: None,
            }),
            ..sample_item(item_id, "t3")
        };
        let shared = vec![by("me", "pli_5"), by("someone_else", "pli_6")];
        let mine = diff_added_item_ids(
            &HashSet::new(),
            &HashSet::new(),
            &shared,
            &["t3".into()],
            Some("me"),
            false,
        );
        assert_eq!(mine, vec!["pli_5"]);

        let fav_after = vec![sample_item("fav_t1", "t1"), sample_item("fav_t3", "t3")];
        let fav_added = diff_added_item_ids(
            &HashSet::new(),
            &before_refs,
            &fav_after,
            &["t1".into(), "t3".into()],
            Some("me"),
            true,
        );
        assert_eq!(fav_added, vec!["fav_t3"]);
    }

    #[test]
    fn copy_helpers_match_expected_phrasing() {
        assert_eq!(format_added_toast("Road Trip"), "Added to Road Trip");
        assert_eq!(
            format_duplicate_prompt("Road Trip", 1),
            "This song is already in \"Road Trip\"."
        );
        assert_eq!(
            format_duplicate_prompt("Road Trip", 5),
            "All 5 songs are already in \"Road Trip\"."
        );
        let t = MusicTrack {
            title: "Beacon Over West Pier".to_string(),
            ..MusicTrack::default()
        };
        assert_eq!(
            format_picker_subtitle(std::slice::from_ref(&t)),
            "Beacon Over West Pier"
        );
        assert_eq!(format_picker_subtitle(&[t.clone(), t]), "2 songs");
    }

    #[test]
    fn too_many_new_songs_retry_and_partial_error_helpers() {
        let retryable = ApiErr {
            status: 503,
            code: "music_too_many_new_songs".to_string(),
            message: "Still looking up new songs".to_string(),
        };
        assert!(is_too_many_new_songs_err(&retryable));

        let other_503 = ApiErr {
            status: 503,
            code: "service_unavailable".to_string(),
            message: "Busy".to_string(),
        };
        assert!(!is_too_many_new_songs_err(&other_503));

        let wrong_status = ApiErr {
            status: 500,
            code: "music_too_many_new_songs".to_string(),
            message: "Error".to_string(),
        };
        assert!(!is_too_many_new_songs_err(&wrong_status));

        assert_eq!(
            format_partial_add_error(500, 820, "Network error"),
            "Added 500 of 820 songs before an error occurred: Network error"
        );
        assert_eq!(
            format_partial_add_error(0, 820, "Network error"),
            "Network error"
        );
    }
}
