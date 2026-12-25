//! Playlist folders tree, Apple-Music-style desktop Library sidebar, folder CRUD modals
//! (with cycle protection and explicit deletion consequences), playlist creation/picker
//! dialogs, and Pins manager (max 6).

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use mchub_models::{
    MusicAlbumSummary, MusicArtistSummary, MusicCreateFolderRequest, MusicCreatePlaylistRequest,
    MusicGenreSummary, MusicLibraryPage, MusicPin, MusicPinInput, MusicPinKind,
    MusicPinsUpdateRequest, MusicPlaylistFolder, MusicPlaylistKind, MusicPlaylistSummary,
    MusicTrack, MusicUpdateFolderRequest, MUSIC_PINS_MAX,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_delete, api_get, api_patch, api_post, api_put, encode_uri_component};
use crate::components::Callout;
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    menu_placement, MenuPlacement, MenuSheetPortal, MusicArtwork, MusicArtworkShape,
};
use crate::music::library_side::library_side;
use crate::music::music_ctx;
use crate::music::ui::NowPlayingBars;
use crate::pages::music::home::browse::{
    is_album_current, is_playlist_current, is_source_current, is_track_current,
};

pub const FOLDER_MAX_DEPTH: usize = 10;

/// Whether a pinned thing is what plays. An artist only when started as such: with one album most
/// of the pins would light up otherwise.
pub fn pin_is_current(pin: &MusicPin) -> Memo<bool> {
    let music = music_ctx();
    let kind = pin.kind;
    let id = pin.target_id.clone();
    Memo::new(move |_| match kind {
        MusicPinKind::Track => is_track_current(music, &id),
        MusicPinKind::Album => is_album_current(music, &id),
        MusicPinKind::Playlist => is_playlist_current(music, &id),
        MusicPinKind::Artist => is_source_current(music, &format!("artist:{id}")),
    })
}

/// The bars of a pinned row while it plays: at its end, or with `disc` on its small cover.
#[component]
pub fn PinPlayingMark(current: Memo<bool>, #[prop(optional)] disc: bool) -> impl IntoView {
    let music = music_ctx();
    let playing = Signal::derive(move || music.is_some_and(|m| m.playing.get()));
    view! {
        <Show when=move || current.get()>
            <NowPlayingBars playing=playing disc=disc />
        </Show>
    }
}

/// Built-in Library navigation categories (customizable order & visibility on desktop and phone).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LibraryCategory {
    Recent,
    Playlists,
    Artists,
    Albums,
    Songs,
    Genres,
    Compilations,
    Composers,
}

impl LibraryCategory {
    pub const DEFAULT_ORDER: [Self; 8] = [
        Self::Recent,
        Self::Playlists,
        Self::Artists,
        Self::Albums,
        Self::Songs,
        Self::Genres,
        Self::Compilations,
        Self::Composers,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Playlists => "playlists",
            Self::Artists => "artists",
            Self::Albums => "albums",
            Self::Songs => "songs",
            Self::Genres => "genres",
            Self::Compilations => "compilations",
            Self::Composers => "composers",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "recent" | "" => Some(Self::Recent),
            "playlists" => Some(Self::Playlists),
            "artists" => Some(Self::Artists),
            "albums" => Some(Self::Albums),
            "songs" => Some(Self::Songs),
            "genres" => Some(Self::Genres),
            "compilations" => Some(Self::Compilations),
            "composers" => Some(Self::Composers),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recently Added",
            Self::Playlists => "Playlists",
            Self::Artists => "Artists",
            Self::Albums => "Albums",
            Self::Songs => "Songs",
            Self::Genres => "Genres",
            Self::Compilations => "Compilations",
            Self::Composers => "Composers",
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            Self::Recent => "/music/library",
            Self::Playlists => "/music/library/playlists",
            Self::Artists => "/music/library/artists",
            Self::Albums => "/music/library/albums",
            Self::Songs => "/music/library/songs",
            Self::Genres => "/music/library/genres",
            Self::Compilations => "/music/library/compilations",
            Self::Composers => "/music/library/composers",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::Recent => IconName::Clock,
            Self::Playlists => IconName::ListMusic,
            Self::Artists => IconName::Mic2,
            Self::Albums => IconName::Disc3,
            Self::Songs => IconName::Music,
            Self::Genres => IconName::Tag,
            Self::Compilations => IconName::Layers,
            Self::Composers => IconName::Piano,
        }
    }
}

/// Returns `true` when the genres endpoint reports real genre content (not only the server's
/// synthetic fallback `"Other"` bucket for untagged live songs).
pub fn has_meaningful_genres(page: &MusicLibraryPage<MusicGenreSummary>) -> bool {
    if page.total > 1 {
        return true;
    }
    if page.total == 1 {
        return page
            .items
            .first()
            .is_some_and(|g| !g.name.trim().eq_ignore_ascii_case("other"));
    }
    false
}

fn is_category_available(
    cat: LibraryCategory,
    has_genres: bool,
    has_composers: bool,
    active_section: &str,
) -> bool {
    match cat {
        LibraryCategory::Genres => has_genres || active_section == "genres",
        LibraryCategory::Composers => has_composers || active_section == "composers",
        _ => true,
    }
}

/// Hide `Genres` and `Composers` from Library navigation unless they have content (or the user
/// is directly viewing that section).
pub fn filter_available_categories(
    categories: &[(LibraryCategory, bool)],
    has_genres: bool,
    has_composers: bool,
    active_section: &str,
) -> Vec<(LibraryCategory, bool)> {
    categories
        .iter()
        .copied()
        .filter(|(cat, _)| is_category_available(*cat, has_genres, has_composers, active_section))
        .collect()
}

/// Toggle visibility of `cat` while ensuring at least one available category remains visible.
pub fn toggle_category_in_order(
    list: &mut [(LibraryCategory, bool)],
    cat: LibraryCategory,
    has_genres: bool,
    has_composers: bool,
    active_section: &str,
) -> bool {
    let visible_count = list
        .iter()
        .filter(|(c, v)| *v && is_category_available(*c, has_genres, has_composers, active_section))
        .count();
    if let Some((_, vis)) = list.iter_mut().find(|(c, _)| *c == cat) {
        if !*vis || visible_count > 1 {
            *vis = !*vis;
            return true;
        }
    }
    false
}

/// Move `cat` up or down among currently available categories (skipping hidden empty ones).
pub fn move_category_in_order(
    list: &mut [(LibraryCategory, bool)],
    cat: LibraryCategory,
    delta: i32,
    has_genres: bool,
    has_composers: bool,
    active_section: &str,
) -> bool {
    let available_indices: Vec<usize> = list
        .iter()
        .enumerate()
        .filter_map(|(i, (c, _))| {
            is_category_available(*c, has_genres, has_composers, active_section).then_some(i)
        })
        .collect();
    let Some(pos) = available_indices.iter().position(|&i| list[i].0 == cat) else {
        return false;
    };
    let target_pos =
        (pos as i32 + delta).clamp(0, available_indices.len().saturating_sub(1) as i32) as usize;
    if target_pos == pos {
        return false;
    }
    list.swap(available_indices[pos], available_indices[target_pos]);
    true
}

/// Flattened folder row with depth for indented trees and parent pickers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatFolderRow {
    pub folder: MusicPlaylistFolder,
    pub depth: usize,
    pub has_children: bool,
    pub direct_playlist_count: usize,
    pub total_playlist_count: usize,
}

/// Depth of `folder_id` in the folder tree (`1` for root folders).
pub fn folder_depth(folders: &[MusicPlaylistFolder], folder_id: &str) -> usize {
    let map: HashMap<&str, Option<&str>> = folders
        .iter()
        .map(|f| (f.id.as_str(), f.parent_id.as_deref()))
        .collect();
    let mut depth = 0usize;
    let mut cur = Some(folder_id);
    let mut seen = HashSet::new();
    while let Some(id) = cur {
        if !seen.insert(id) || !map.contains_key(id) {
            break;
        }
        depth += 1;
        cur = map.get(id).copied().flatten();
    }
    depth
}

/// Height of the subtree rooted at `folder_id` (`1` for a leaf folder).
pub fn folder_subtree_height(folders: &[MusicPlaylistFolder], root_id: &str) -> usize {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for f in folders {
        if let Some(pid) = f.parent_id.as_deref() {
            children.entry(pid).or_default().push(f.id.as_str());
        }
    }
    let mut max_h = 1usize;
    let mut stack = vec![(root_id, 1usize)];
    let mut seen = HashSet::new();
    while let Some((id, d)) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        max_h = max_h.max(d);
        if let Some(kids) = children.get(id) {
            for &kid in kids {
                stack.push((kid, d + 1));
            }
        }
    }
    max_h
}

/// All descendant folder IDs under `root_id` (excluding `root_id` itself).
pub fn descendant_folder_ids(folders: &[MusicPlaylistFolder], root_id: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack = vec![root_id];
    while let Some(cur) = stack.pop() {
        for f in folders {
            if f.parent_id.as_deref() == Some(cur) && out.insert(f.id.clone()) {
                stack.push(f.id.as_str());
            }
        }
    }
    out
}

/// True when `moving_id` (or a new folder when `None`) can be placed inside `parent_id`
/// without creating a cycle or exceeding `FOLDER_MAX_DEPTH`.
pub fn can_place_in_folder(
    folders: &[MusicPlaylistFolder],
    moving_id: Option<&str>,
    parent_id: &str,
) -> bool {
    if moving_id == Some(parent_id) {
        return false;
    }
    if let Some(mid) = moving_id {
        if descendant_folder_ids(folders, mid).contains(parent_id) {
            return false;
        }
    }
    let parent_depth = folder_depth(folders, parent_id);
    if parent_depth == 0 {
        return false;
    }
    let moving_height = moving_id
        .map(|mid| folder_subtree_height(folders, mid))
        .unwrap_or(1);
    parent_depth + moving_height <= FOLDER_MAX_DEPTH
}

/// Flattens `folders` in tree order with depth, direct/subtree playlist counts, and child flag.
pub fn flatten_folder_tree(
    folders: &[MusicPlaylistFolder],
    playlists: &[MusicPlaylistSummary],
) -> Vec<FlatFolderRow> {
    let mut by_parent: HashMap<Option<&str>, Vec<&MusicPlaylistFolder>> = HashMap::new();
    let valid_ids: HashSet<&str> = folders.iter().map(|f| f.id.as_str()).collect();
    for f in folders {
        let parent = f
            .parent_id
            .as_deref()
            .filter(|pid| valid_ids.contains(pid) && *pid != f.id.as_str());
        by_parent.entry(parent).or_default().push(f);
    }
    for kids in by_parent.values_mut() {
        kids.sort_by(|a, b| {
            a.sort_key
                .cmp(&b.sort_key)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let mut direct_pl: HashMap<&str, usize> = HashMap::new();
    for p in playlists {
        if let Some(fid) = p.folder_id.as_deref() {
            *direct_pl.entry(fid).or_insert(0) += 1;
        }
    }

    fn subtree_pl_count(
        fid: &str,
        by_parent: &HashMap<Option<&str>, Vec<&MusicPlaylistFolder>>,
        direct_pl: &HashMap<&str, usize>,
        visited: &mut HashSet<String>,
    ) -> usize {
        if !visited.insert(fid.to_string()) {
            return 0;
        }
        let mut total = *direct_pl.get(fid).unwrap_or(&0);
        if let Some(kids) = by_parent.get(&Some(fid)) {
            for k in kids {
                total += subtree_pl_count(&k.id, by_parent, direct_pl, visited);
            }
        }
        total
    }

    let mut out = Vec::with_capacity(folders.len());
    let mut visited = HashSet::new();

    fn walk(
        parent: Option<&str>,
        depth: usize,
        by_parent: &HashMap<Option<&str>, Vec<&MusicPlaylistFolder>>,
        direct_pl: &HashMap<&str, usize>,
        visited: &mut HashSet<String>,
        out: &mut Vec<FlatFolderRow>,
    ) {
        let Some(kids) = by_parent.get(&parent) else {
            return;
        };
        for f in kids {
            if !visited.insert(f.id.clone()) {
                continue;
            }
            let has_children = by_parent
                .get(&Some(f.id.as_str()))
                .is_some_and(|v| !v.is_empty());
            let direct = *direct_pl.get(f.id.as_str()).unwrap_or(&0);
            let mut sub_seen = HashSet::new();
            let total = subtree_pl_count(&f.id, by_parent, direct_pl, &mut sub_seen);
            out.push(FlatFolderRow {
                folder: (*f).clone(),
                depth,
                has_children,
                direct_playlist_count: direct,
                total_playlist_count: total,
            });
            walk(Some(&f.id), depth + 1, by_parent, direct_pl, visited, out);
        }
    }

    walk(None, 0, &by_parent, &direct_pl, &mut visited, &mut out);
    out
}

/// Computes the exact consequences of deleting `folder` (matches server re-parenting behavior).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderDeleteImpact {
    pub direct_playlists: usize,
    pub direct_subfolders: usize,
    pub destination_label: String,
}

pub fn folder_delete_impact(
    folder: &MusicPlaylistFolder,
    folders: &[MusicPlaylistFolder],
    playlists: &[MusicPlaylistSummary],
) -> FolderDeleteImpact {
    let direct_playlists = playlists
        .iter()
        .filter(|p| p.folder_id.as_deref() == Some(folder.id.as_str()))
        .count();
    let direct_subfolders = folders
        .iter()
        .filter(|f| f.parent_id.as_deref() == Some(folder.id.as_str()))
        .count();
    let destination_label = folder
        .parent_id
        .as_deref()
        .and_then(|pid| folders.iter().find(|f| f.id == pid))
        .map(|p| format!("folder \"{}\"", p.title))
        .unwrap_or_else(|| "the top level of Playlists".to_string());
    FolderDeleteImpact {
        direct_playlists,
        direct_subfolders,
        destination_label,
    }
}

/// Target route for any `MusicPin`.
pub fn pin_href(pin: &MusicPin) -> String {
    match pin.kind {
        MusicPinKind::Playlist => {
            format!("/music/playlist/{}", encode_uri_component(&pin.target_id))
        }
        MusicPinKind::Album => format!(
            "/music/library/album/{}",
            encode_uri_component(&pin.target_id)
        ),
        MusicPinKind::Artist => format!(
            "/music/library/artist/{}",
            encode_uri_component(&pin.target_id)
        ),
        MusicPinKind::Track => format!("/music/track/{}", encode_uri_component(&pin.target_id)),
    }
}

/// Adds or removes a pin via `GET /pins` + `PUT /pins`, respecting `MUSIC_PINS_MAX = 6`.
pub async fn toggle_music_pin(
    kind: MusicPinKind,
    target_id: &str,
) -> Result<(bool, Vec<MusicPin>), String> {
    let current = api_get::<Vec<MusicPin>>("/api/hub/music/pins")
        .await
        .map_err(|e| e.message)?;
    let exists = current
        .iter()
        .any(|p| p.kind == kind && p.target_id == target_id);
    let mut next_inputs: Vec<MusicPinInput> = current
        .iter()
        .filter(|p| !(p.kind == kind && p.target_id == target_id))
        .map(|p| MusicPinInput {
            kind: p.kind,
            target_id: p.target_id.clone(),
        })
        .collect();
    let now_pinned = if exists {
        false
    } else {
        if next_inputs.len() >= MUSIC_PINS_MAX {
            return Err(format!(
                "You can pin up to {MUSIC_PINS_MAX} items. Unpin an item first."
            ));
        }
        next_inputs.push(MusicPinInput {
            kind,
            target_id: target_id.to_string(),
        });
        true
    };
    let saved = api_put::<MusicPinsUpdateRequest, Vec<MusicPin>>(
        "/api/hub/music/pins",
        &MusicPinsUpdateRequest { pins: next_inputs },
    )
    .await
    .map_err(|e| e.message)?;
    Ok((now_pinned, saved))
}

/// Mode for `<FolderModal />`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderModalMode {
    Create { parent_id: Option<String> },
    Edit(MusicPlaylistFolder),
}

/// Create, rename, or move a playlist folder (`POST /folders`, `PATCH /folders/{id}`).
#[component]
pub fn FolderModal(
    mode: RwSignal<Option<FolderModalMode>>,
    folders: Signal<Vec<MusicPlaylistFolder>>,
    on_saved: Callback<MusicPlaylistFolder>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);

    let title = RwSignal::new(String::new());
    let parent_id = RwSignal::new(String::new());
    let saving = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);

    Effect::new(move |_| {
        let Some(m) = mode.get() else {
            return;
        };
        err_msg.set(None);
        match m {
            FolderModalMode::Create { parent_id: pid } => {
                title.set(String::new());
                parent_id.set(pid.unwrap_or_default());
            }
            FolderModalMode::Edit(f) => {
                title.set(f.title);
                parent_id.set(f.parent_id.unwrap_or_default());
            }
        }
    });

    let close = move || {
        if !saving.get_untracked() {
            mode.set(None);
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && mode.with_untracked(Option::is_some) && !saving.get_untracked() {
            mode.set(None);
        }
    });
    on_cleanup(move || esc_handle.remove());

    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if saving.get_untracked() {
            return;
        }
        let clean_title = title.get_untracked().trim().to_string();
        if clean_title.is_empty() {
            err_msg.set(Some("Enter a folder name.".to_string()));
            return;
        }
        let Some(cur) = mode.get_untracked() else {
            return;
        };
        let target_parent = {
            let p = parent_id.get_untracked().trim().to_string();
            (!p.is_empty()).then_some(p)
        };
        saving.set(true);
        err_msg.set(None);
        spawn_local(async move {
            let res = match cur {
                FolderModalMode::Create { .. } => {
                    api_post::<MusicCreateFolderRequest, MusicPlaylistFolder>(
                        "/api/hub/music/folders",
                        &MusicCreateFolderRequest {
                            title: clean_title,
                            parent_id: target_parent,
                        },
                    )
                    .await
                }
                FolderModalMode::Edit(existing) => {
                    let url = format!(
                        "/api/hub/music/folders/{}",
                        encode_uri_component(&existing.id)
                    );
                    api_patch::<MusicUpdateFolderRequest, MusicPlaylistFolder>(
                        &url,
                        &MusicUpdateFolderRequest {
                            title: Some(clean_title),
                            parent_id: Some(target_parent),
                            sort_key: None,
                        },
                    )
                    .await
                }
            };
            let _ = saving.try_set(false);
            match res {
                Ok(saved) => {
                    app.show_toast("ok", format!("Saved folder \"{}\".", saved.title));
                    let _ = on_saved.try_run(saved);
                    let _ = mode.try_set(None);
                }
                Err(e) => {
                    let _ = err_msg.try_set(Some(e.message));
                }
            }
        });
    };

    view! {
        <Show when=move || mode.with(Option::is_some)>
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
                    class="mh-modal mu-dlg"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-fld-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="mu-fld-modal-title" class="mh-dialog-title">
                                {move || match mode.get() {
                                    Some(FolderModalMode::Edit(_)) => "Edit Folder",
                                    _ => "New Playlist Folder",
                                }}
                            </h2>
                            <p class="mh-dialog-sub">
                                "Organize playlists into nested folders (up to 10 levels deep)."
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close folder dialog"
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <form on:submit=submit>
                        <div class="mh-dialog-body">
                            {move || err_msg.get().map(|e| view! {
                                <Callout tone="bad" title="Could not save folder" body=e />
                            })}

                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Folder name"</span></span>
                                <input
                                    type="text"
                                    class="af-v2-input"
                                    maxlength="120"
                                    required=true
                                    placeholder="e.g. Workout & Running"
                                    prop:value=move || title.get()
                                    on:input=move |ev| title.set(event_target_value(&ev))
                                />
                            </label>

                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Parent folder"</span></span>
                                <select
                                    class="af-v2-select"
                                    prop:value=move || parent_id.get()
                                    on:change=move |ev| parent_id.set(event_target_value(&ev))
                                >
                                    <option value="">"Top level (No parent folder)"</option>
                                    {move || {
                                        let all = folders.get();
                                        let moving = match mode.get() {
                                            Some(FolderModalMode::Edit(f)) => Some(f.id),
                                            _ => None,
                                        };
                                        let flat = flatten_folder_tree(&all, &[]);
                                        flat.into_iter()
                                            .filter(|row| {
                                                can_place_in_folder(
                                                    &all,
                                                    moving.as_deref(),
                                                    &row.folder.id,
                                                )
                                            })
                                            .map(|row| {
                                                let prefix = "  ".repeat(row.depth);
                                                let label = format!("{prefix}{}", row.folder.title);
                                                let is_sel = parent_id.get_untracked() == row.folder.id;
                                                view! {
                                                    <option value=row.folder.id selected=is_sel>{label}</option>
                                                }
                                            })
                                            .collect_view()
                                    }}
                                </select>
                            </label>
                        </div>

                        <div class="mh-dialog-foot">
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
                                disabled=move || saving.get() || title.with(|t| t.trim().is_empty())
                            >
                                {move || if saving.get() { "Saving…" } else { "Save Folder" }}
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}

/// Delete folder confirmation modal explaining exact re-parenting consequences.
#[component]
pub fn DeleteFolderModal(
    target: RwSignal<Option<MusicPlaylistFolder>>,
    folders: Signal<Vec<MusicPlaylistFolder>>,
    playlists: Signal<Vec<MusicPlaylistSummary>>,
    on_deleted: Callback<String>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);
    let deleting = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);

    let close = move || {
        if !deleting.get_untracked() {
            target.set(None);
            err_msg.set(None);
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape"
            && target.with_untracked(Option::is_some)
            && !deleting.get_untracked()
        {
            target.set(None);
        }
    });
    on_cleanup(move || esc_handle.remove());

    view! {
        <Show when=move || target.with(Option::is_some)>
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
                    class="mh-modal mu-dlg"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-del-fld-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    {move || {
                        let Some(folder) = target.get() else {
                            return ().into_any();
                        };
                        let impact = folder_delete_impact(&folder, &folders.get(), &playlists.get());
                        let fid = folder.id.clone();
                        let fname = folder.title.clone();
                        let summary_copy = match (impact.direct_playlists, impact.direct_subfolders) {
                            (0, 0) => format!(
                                "Folder \"{}\" is empty and will be removed.",
                                folder.title
                            ),
                            (p, 0) => format!(
                                "{} {} inside \"{}\" will move up to {}. No playlists or songs will be deleted.",
                                p,
                                if p == 1 { "playlist" } else { "playlists" },
                                folder.title,
                                impact.destination_label
                            ),
                            (0, s) => format!(
                                "{} {} inside \"{}\" will move up to {}. No playlists or songs will be deleted.",
                                s,
                                if s == 1 { "subfolder" } else { "subfolders" },
                                folder.title,
                                impact.destination_label
                            ),
                            (p, s) => format!(
                                "{} {} and {} {} inside \"{}\" will move up to {}. No playlists or songs will be deleted.",
                                p,
                                if p == 1 { "playlist" } else { "playlists" },
                                s,
                                if s == 1 { "subfolder" } else { "subfolders" },
                                folder.title,
                                impact.destination_label
                            ),
                        };

                        view! {
                            <div class="mh-dialog-head">
                                <div class="mh-dialog-head-copy">
                                    <h2 id="mu-del-fld-title" class="mh-dialog-title">
                                        {format!("Delete Folder \"{}\"?", folder.title)}
                                    </h2>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-icon-btn"
                                    data-variant="ghost"
                                    aria-label="Close delete folder dialog"
                                    on:click=move |_| close()
                                >
                                    <Icon name=IconName::X class="af-icon--sm" />
                                </button>
                            </div>
                            <div class="mh-dialog-body">
                                {move || err_msg.get().map(|e| view! {
                                    <Callout tone="bad" title="Could not delete folder" body=e />
                                })}
                                <Callout tone="warn" title="What happens next" body=summary_copy />
                            </div>
                            <div class="mh-dialog-foot">
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    disabled=move || deleting.get()
                                    on:click=move |_| close()
                                >
                                    "Cancel"
                                </button>
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    data-tone="bad"
                                    disabled=move || deleting.get()
                                    on:click=move |_| {
                                        let id_del = fid.clone();
                                        let nm = fname.clone();
                                        deleting.set(true);
                                        err_msg.set(None);
                                        spawn_local(async move {
                                            let url = format!(
                                                "/api/hub/music/folders/{}",
                                                encode_uri_component(&id_del)
                                            );
                                            match api_delete::<serde_json::Value>(&url).await {
                                                Ok(_) => {
                                                    let _ = deleting.try_set(false);
                                                    app.show_toast("ok", format!("Deleted folder \"{nm}\"."));
                                                    let _ = on_deleted.try_run(id_del);
                                                    let _ = target.try_set(None);
                                                }
                                                Err(e) => {
                                                    let _ = deleting.try_set(false);
                                                    let _ = err_msg.try_set(Some(e.message));
                                                }
                                            }
                                        });
                                    }
                                >
                                    {move || if deleting.get() { "Deleting…" } else { "Delete Folder" }}
                                </button>
                            </div>
                        }.into_any()
                    }}
                </div>
            </div>
        </Show>
    }
}

/// Quick modal to create a new standard user playlist (`POST /api/hub/music/playlists`).
#[component]
pub fn CreatePlaylistModal(
    open: RwSignal<bool>,
    #[prop(optional)] default_folder_id: Signal<Option<String>>,
    #[prop(optional)] initial_tracks: Signal<Vec<MusicTrack>>,
    folders: Signal<Vec<MusicPlaylistFolder>>,
    on_created: Callback<MusicPlaylistSummary>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);

    let title = RwSignal::new(String::new());
    let description = RwSignal::new(String::new());
    let folder_id = RwSignal::new(String::new());
    let collaborative = RwSignal::new(false);
    let saving = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);

    Effect::new(move |_| {
        if open.get() {
            title.set(String::new());
            description.set(String::new());
            folder_id.set(default_folder_id.get_untracked().unwrap_or_default());
            collaborative.set(false);
            err_msg.set(None);
        }
    });

    let close = move || {
        if !saving.get_untracked() {
            open.set(false);
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape"
            && open.try_get_untracked().unwrap_or(false)
            && !saving.get_untracked()
        {
            open.set(false);
        }
    });
    on_cleanup(move || esc_handle.remove());

    let submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if saving.get_untracked() {
            return;
        }
        let clean_title = title.get_untracked().trim().to_string();
        if clean_title.is_empty() {
            err_msg.set(Some("Enter a playlist name.".to_string()));
            return;
        }
        let desc = description.get_untracked().trim().to_string();
        let fld = {
            let f = folder_id.get_untracked().trim().to_string();
            (!f.is_empty()).then_some(f)
        };
        let refs: Vec<String> = initial_tracks
            .get_untracked()
            .into_iter()
            .map(|t| t.track_ref)
            .collect();
        let collab = collaborative.get_untracked();

        saving.set(true);
        err_msg.set(None);
        spawn_local(async move {
            match api_post::<MusicCreatePlaylistRequest, MusicPlaylistSummary>(
                "/api/hub/music/playlists",
                &MusicCreatePlaylistRequest {
                    title: clean_title,
                    description: desc,
                    kind: MusicPlaylistKind::User,
                    folder_id: fld,
                    collaborative: collab,
                    rules: None,
                    track_refs: refs,
                },
            )
            .await
            {
                Ok(created) => {
                    let _ = saving.try_set(false);
                    app.show_toast("ok", format!("Created playlist \"{}\".", created.title));
                    let _ = on_created.try_run(created);
                    let _ = open.try_set(false);
                }
                Err(e) => {
                    let _ = saving.try_set(false);
                    let _ = err_msg.try_set(Some(e.message));
                }
            }
        });
    };

    view! {
        <Show when=move || open.get()>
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
                    class="mh-modal mu-dlg"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-new-pl-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="mu-new-pl-title" class="mh-dialog-title">"New Playlist"</h2>
                            {move || {
                                let n = initial_tracks.with(Vec::len);
                                (n > 0).then(|| view! {
                                    <p class="mh-dialog-sub">
                                        {format!("Will include {n} selected {}.", if n == 1 { "song" } else { "songs" })}
                                    </p>
                                })
                            }}
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close new playlist dialog"
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <form on:submit=submit>
                        <div class="mh-dialog-body">
                            {move || err_msg.get().map(|e| view! {
                                <Callout tone="bad" title="Could not create playlist" body=e />
                            })}

                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Title"</span></span>
                                <input
                                    type="text"
                                    class="af-v2-input"
                                    maxlength="200"
                                    required=true
                                    placeholder="Playlist name"
                                    prop:value=move || title.get()
                                    on:input=move |ev| title.set(event_target_value(&ev))
                                />
                            </label>

                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Description"</span></span>
                                <textarea
                                    class="af-v2-input mu-textarea"
                                    rows="3"
                                    maxlength="2000"
                                    placeholder="Optional description"
                                    prop:value=move || description.get()
                                    on:input=move |ev| description.set(event_target_value(&ev))
                                ></textarea>
                            </label>

                            <label class="af-v2-field">
                                <span class="mu-field-label"><span>"Folder"</span></span>
                                <select
                                    class="af-v2-select"
                                    prop:value=move || folder_id.get()
                                    on:change=move |ev| folder_id.set(event_target_value(&ev))
                                >
                                    <option value="">"None (Top level)"</option>
                                    {move || {
                                        let flat = flatten_folder_tree(&folders.get(), &[]);
                                        flat.into_iter().map(|row| {
                                            let lbl = format!("{}{}", "  ".repeat(row.depth), row.folder.title);
                                            let sel = folder_id.get_untracked() == row.folder.id;
                                            view! { <option value=row.folder.id selected=sel>{lbl}</option> }
                                        }).collect_view()
                                    }}
                                </select>
                            </label>

                            <label class="mu-checkbox-label">
                                <input
                                    type="checkbox"
                                    prop:checked=move || collaborative.get()
                                    on:change=move |ev| collaborative.set(event_target_checked(&ev))
                                />
                                <span>"Collaborative: people you invite can add and reorder songs"</span>
                            </label>
                        </div>

                        <div class="mh-dialog-foot">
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
                                disabled=move || saving.get() || title.with(|t| t.trim().is_empty())
                            >
                                {move || if saving.get() { "Creating…" } else { "Create Playlist" }}
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}

/// Manage up to 6 Library Pins (reorder, remove, and pin playlists, albums, or artists).
#[component]
pub fn ManagePinsModal(
    open: RwSignal<bool>,
    pins: RwSignal<Vec<MusicPin>>,
    playlists: Signal<Vec<MusicPlaylistSummary>>,
    on_updated: Callback<Vec<MusicPin>>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);

    let albums = RwSignal::new(Vec::<MusicAlbumSummary>::new());
    let artists = RwSignal::new(Vec::<MusicArtistSummary>::new());
    let add_tab = RwSignal::new("playlists");
    let saving = RwSignal::new(false);
    let err_msg = RwSignal::new(None::<String>);

    Effect::new(move |_| {
        if !open.get() {
            return;
        }
        err_msg.set(None);
        spawn_local(async move {
            if let Ok(p) = api_get::<mchub_models::MusicLibraryPage<MusicAlbumSummary>>(
                "/api/hub/music/library/albums?limit=40",
            )
            .await
            {
                let _ = albums.try_set(p.items);
            }
            if let Ok(p) = api_get::<mchub_models::MusicLibraryPage<MusicArtistSummary>>(
                "/api/hub/music/library/artists?limit=40",
            )
            .await
            {
                let _ = artists.try_set(p.items);
            }
        });
    });

    let persist_pins = move |next: Vec<MusicPinInput>| {
        saving.set(true);
        err_msg.set(None);
        spawn_local(async move {
            match api_put::<MusicPinsUpdateRequest, Vec<MusicPin>>(
                "/api/hub/music/pins",
                &MusicPinsUpdateRequest { pins: next },
            )
            .await
            {
                Ok(saved) => {
                    let _ = saving.try_set(false);
                    let _ = pins.try_set(saved.clone());
                    let _ = on_updated.try_run(saved);
                }
                Err(e) => {
                    let _ = saving.try_set(false);
                    let _ = err_msg.try_set(Some(e.message));
                }
            }
        });
    };

    let close = move || {
        if !saving.get_untracked() {
            open.set(false);
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            close();
        }
    });
    on_cleanup(move || esc_handle.remove());

    view! {
        <Show when=move || open.get()>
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
                    class="mh-modal mu-dlg mu-pins-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-pins-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="mu-pins-modal-title" class="mh-dialog-title">
                                {move || format!("Pinned Items ({}/{MUSIC_PINS_MAX})", pins.with(Vec::len))}
                            </h2>
                            <p class="mh-dialog-sub">
                                "Pin up to 6 favorites to the top of your Library."
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Pinned Items"
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <div class="mh-dialog-body">
                        {move || err_msg.get().map(|e| view! {
                            <Callout tone="bad" title="Could not update pins" body=e />
                        })}

                        <div class="mu-pins-current">
                            {move || {
                                let list = pins.get();
                                if list.is_empty() {
                                    return view! {
                                        <p class="mu-subtitle">"Nothing pinned yet. Pick up to 6 items below."</p>
                                    }.into_any();
                                }
                                let len = list.len();
                                view! {
                                    <div class="mu-pins-edit-list">
                                        {list.into_iter().enumerate().map(|(idx, pin)| {
                                            let shape = if pin.kind == MusicPinKind::Artist {
                                                MusicArtworkShape::Circle
                                            } else {
                                                MusicArtworkShape::Square
                                            };
                                            let kind_lbl = match pin.kind {
                                                MusicPinKind::Playlist => "Playlist",
                                                MusicPinKind::Album => "Album",
                                                MusicPinKind::Artist => "Artist",
                                                MusicPinKind::Track => "Song",
                                            };
                                            view! {
                                                <div class="mu-pins-edit-row">
                                                    <MusicArtwork art=pin.art.clone() alt=pin.title.clone() size=40 shape=shape thumb=true />
                                                    <div class="mu-pins-edit-copy">
                                                        <span class="mu-card-title">{pin.title.clone()}</span>
                                                        <span class="mu-card-meta">
                                                            {pin.subtitle.clone().unwrap_or_else(|| kind_lbl.to_string())}
                                                        </span>
                                                    </div>
                                                    <div class="mu-pins-edit-actions">
                                                        <button
                                                            type="button"
                                                            class="af-v2-icon-btn"
                                                            data-variant="ghost"
                                                            aria-label="Move pin up"
                                                            disabled=move || idx == 0 || saving.get()
                                                            on:click=move |_| {
                                                                let mut next: Vec<MusicPinInput> = pins.with_untracked(|l| {
                                                                    l.iter().map(|p| MusicPinInput { kind: p.kind, target_id: p.target_id.clone() }).collect()
                                                                });
                                                                if idx > 0 && idx < next.len() {
                                                                    next.swap(idx, idx - 1);
                                                                    persist_pins(next);
                                                                }
                                                            }
                                                        >
                                                            <Icon name=IconName::ArrowUp class="af-icon--sm" />
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="af-v2-icon-btn"
                                                            data-variant="ghost"
                                                            aria-label="Move pin down"
                                                            disabled=move || { idx + 1 >= len || saving.get() }
                                                            on:click=move |_| {
                                                                let mut next: Vec<MusicPinInput> = pins.with_untracked(|l| {
                                                                    l.iter().map(|p| MusicPinInput { kind: p.kind, target_id: p.target_id.clone() }).collect()
                                                                });
                                                                if idx + 1 < next.len() {
                                                                    next.swap(idx, idx + 1);
                                                                    persist_pins(next);
                                                                }
                                                            }
                                                        >
                                                            <Icon name=IconName::ArrowDown class="af-icon--sm" />
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class="af-v2-icon-btn"
                                                            data-variant="ghost"
                                                            aria-label=format!("Unpin {}", pin.title)
                                                            disabled=move || saving.get()
                                                            on:click=move |_| {
                                                                let mut next: Vec<MusicPinInput> = pins.with_untracked(|l| {
                                                                    l.iter().map(|p| MusicPinInput { kind: p.kind, target_id: p.target_id.clone() }).collect()
                                                                });
                                                                if idx < next.len() {
                                                                    next.remove(idx);
                                                                    persist_pins(next);
                                                                }
                                                            }
                                                        >
                                                            <Icon name=IconName::PinOff class="af-icon--sm" />
                                                        </button>
                                                    </div>
                                                </div>
                                            }
                                        }).collect_view()}
                                    </div>
                                }.into_any()
                            }}
                        </div>

                        <div class="mu-pins-add">
                            <div class="af-v2-seg" role="tablist" aria-label="Add pin from category">
                                {[("playlists", "Playlists"), ("albums", "Albums"), ("artists", "Artists")]
                                    .into_iter()
                                    .map(|(k, lbl)| view! {
                                        <button
                                            type="button"
                                            class=move || {
                                                if add_tab.get() == k {
                                                    "af-v2-seg-btn af-v2-seg-btn--active"
                                                } else {
                                                    "af-v2-seg-btn"
                                                }
                                            }
                                            role="tab"
                                            aria-selected=move || (add_tab.get() == k).to_string()
                                            aria-pressed=move || (add_tab.get() == k).to_string()
                                            on:click=move |_| add_tab.set(k)
                                        >
                                            {lbl}
                                        </button>
                                    })
                                    .collect_view()}
                            </div>

                            <div class="mu-pins-candidates">
                                {move || {
                                    let current_pins = pins.get();
                                    let at_cap = current_pins.len() >= MUSIC_PINS_MAX;
                                    let is_pinned = |kind: MusicPinKind, id: &str| {
                                        current_pins.iter().any(|p| p.kind == kind && p.target_id == id)
                                    };
                                    let add_one = move |kind: MusicPinKind, id: String| {
                                        let mut next: Vec<MusicPinInput> = pins.with_untracked(|l| {
                                            l.iter().map(|p| MusicPinInput { kind: p.kind, target_id: p.target_id.clone() }).collect()
                                        });
                                        if next.len() >= MUSIC_PINS_MAX {
                                            app.show_toast("warn", format!("Maximum of {MUSIC_PINS_MAX} pins reached."));
                                            return;
                                        }
                                        if !next.iter().any(|p| p.kind == kind && p.target_id == id) {
                                            next.push(MusicPinInput { kind, target_id: id });
                                            persist_pins(next);
                                        }
                                    };

                                    match add_tab.get() {
                                        "albums" => view! {
                                            <div class="mu-pins-cand-list">
                                                {albums.get().into_iter().filter(|a| !is_pinned(MusicPinKind::Album, &a.id)).take(20).map(|alb| {
                                                    let aid = alb.id.clone();
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="mu-pl-picker-row"
                                                            disabled=move || at_cap || saving.get()
                                                            on:click=move |_| add_one(MusicPinKind::Album, aid.clone())
                                                        >
                                                            <MusicArtwork art=alb.art.clone() alt=alb.title.clone() size=40 thumb=true />
                                                            <span class="mu-pl-picker-copy">
                                                                <span class="mu-card-title">{alb.title}</span>
                                                            </span>
                                                            <Icon name=IconName::Pin class="af-icon--sm" />
                                                        </button>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any(),
                                        "artists" => view! {
                                            <div class="mu-pins-cand-list">
                                                {artists.get().into_iter().filter(|a| !is_pinned(MusicPinKind::Artist, &a.id)).take(20).map(|art| {
                                                    let aid = art.id.clone();
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="mu-pl-picker-row"
                                                            disabled=move || at_cap || saving.get()
                                                            on:click=move |_| add_one(MusicPinKind::Artist, aid.clone())
                                                        >
                                                            <MusicArtwork art=art.art.clone() alt=art.name.clone() size=40 shape=MusicArtworkShape::Circle thumb=true />
                                                            <span class="mu-pl-picker-copy">
                                                                <span class="mu-card-title">{art.name}</span>
                                                            </span>
                                                            <Icon name=IconName::Pin class="af-icon--sm" />
                                                        </button>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any(),
                                        _ => view! {
                                            <div class="mu-pins-cand-list">
                                                {playlists.get().into_iter().filter(|p| !is_pinned(MusicPinKind::Playlist, &p.id)).take(20).map(|pl| {
                                                    let pid = pl.id.clone();
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="mu-pl-picker-row"
                                                            disabled=move || at_cap || saving.get()
                                                            on:click=move |_| add_one(MusicPinKind::Playlist, pid.clone())
                                                        >
                                                            <MusicArtwork art=pl.art.clone() tiles=pl.cover_arts.clone() alt=pl.title.clone() size=40 thumb=true />
                                                            <span class="mu-pl-picker-copy">
                                                                <span class="mu-card-title">{pl.title}</span>
                                                            </span>
                                                            <Icon name=IconName::Pin class="af-icon--sm" />
                                                        </button>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any(),
                                    }
                                }}
                            </div>
                        </div>
                    </div>

                    <div class="mh-dialog-foot">
                        <button type="button" class="af-v2-btn" on:click=move |_| close()>
                            "Done"
                        </button>
                    </div>
                </div>
            </div>
        </Show>
    }
}

/// Apple-Music-Mac-app desktop Library sidebar with Pinned items, customizable Library
/// categories, and expandable nested Playlist Folders + Playlists tree.
#[component]
fn SidebarFolderOverflowMenu(
    folder: MusicPlaylistFolder,
    open_folder_menu: RwSignal<Option<String>>,
    create_menu_open: RwSignal<bool>,
    on_new_playlist: Callback<Option<String>>,
    on_new_smart: Callback<Option<String>>,
    on_new_folder: Callback<Option<String>>,
    on_edit_folder: Callback<MusicPlaylistFolder>,
    on_delete_folder: Callback<MusicPlaylistFolder>,
) -> impl IntoView {
    let fid = StoredValue::new(folder.id.clone());
    let title = StoredValue::new(folder.title.clone());
    let folder_sv = StoredValue::new(folder);
    let btn_ref = NodeRef::<leptos::html::Button>::new();
    let placement = RwSignal::new(MenuPlacement::default());
    let is_open = Memo::new(move |_| {
        fid.with_value(|id| open_folder_menu.with(|cur| cur.as_deref() == Some(id.as_str())))
    });

    Effect::new(move |prev: Option<bool>| {
        let open = is_open.get();
        if open && prev != Some(true) {
            if let Some(btn) = btn_ref.get_untracked() {
                placement.set(menu_placement(&btn));
            }
        }
        open
    });

    let close_self = move || {
        let matches = fid
            .try_with_value(|id| {
                open_folder_menu
                    .try_with_untracked(|cur| cur.as_deref() == Some(id.as_str()))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if matches {
            let _ = open_folder_menu.try_set(None);
        }
    };

    view! {
        <div class="mu-menu-wrap" data-mu-fld-menu="1" data-mu-track-menu="1">
            <button
                node_ref=btn_ref
                type="button"
                class="af-v2-icon-btn af-v2-icon-btn--sm mu-lib-fld-more"
                data-variant="ghost"
                aria-haspopup="menu"
                aria-expanded=move || is_open.get().to_string()
                aria-label=format!("Actions for folder {}", title.get_value())
                on:click=move |ev| {
                    ev.stop_propagation();
                    create_menu_open.set(false);
                    let id = fid.get_value();
                    open_folder_menu.update(|cur| {
                        if cur.as_deref() == Some(id.as_str()) {
                            *cur = None;
                        } else {
                            *cur = Some(id);
                        }
                    });
                }
                on:keydown=move |ev| {
                    if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                        && !is_open.get_untracked()
                    {
                        ev.prevent_default();
                        ev.stop_propagation();
                        create_menu_open.set(false);
                        open_folder_menu.set(Some(fid.get_value()));
                    }
                }
            >
                <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
            </button>
            <Show when=move || is_open.get()>
                <MenuSheetPortal
                    placement=placement.into()
                    trigger_ref=btn_ref
                    title=title.get_value()
                    aria_label=format!("Actions for folder {}", title.get_value())
                    menu_class="mu-head-menu"
                    on_close=Callback::new(move |()| close_self())
                >
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            close_self();
                            on_new_playlist.run(Some(fid.get_value()));
                        }
                    >
                        <Icon name=IconName::ListPlus class="af-icon--sm" />
                        <span>"New Playlist Here"</span>
                    </button>
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            close_self();
                            on_new_smart.run(Some(fid.get_value()));
                        }
                    >
                        <Icon name=IconName::Sparkles class="af-icon--sm" />
                        <span>"New Smart Playlist Here"</span>
                    </button>
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            close_self();
                            on_new_folder.run(Some(fid.get_value()));
                        }
                    >
                        <Icon name=IconName::FolderPlus class="af-icon--sm" />
                        <span>"New Subfolder"</span>
                    </button>
                    <div class="mh-menu-divider" role="separator"></div>
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            close_self();
                            on_edit_folder.run(folder_sv.get_value());
                        }
                    >
                        <Icon name=IconName::Pencil class="af-icon--sm" />
                        <span>"Rename / Move"</span>
                    </button>
                    <button
                        type="button"
                        class="mh-menu-item"
                        role="menuitem"
                        on:click=move |_| {
                            close_self();
                            on_delete_folder.run(folder_sv.get_value());
                        }
                    >
                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                        <span>"Delete Folder"</span>
                    </button>
                </MenuSheetPortal>
            </Show>
        </div>
    }
}

/// Rows that hold the place of what is still loading.
fn side_bones(count: usize) -> AnyView {
    (0..count)
        .map(|_| {
            view! {
                <div class="mu-lib-side-item mu-bones mu-lib-side-bone" aria-hidden="true">
                    <span class="af-v2-skeleton mu-bone mu-lib-side-icon"></span>
                    <span class="af-v2-skeleton mu-bone mu-bone--line"></span>
                </div>
            }
        })
        .collect_view()
        .into_any()
}

#[component]
pub fn LibraryDesktopSidebar(
    active_section: Signal<String>,
    active_playlist_id: Signal<Option<String>>,
    categories: Signal<Vec<(LibraryCategory, bool)>>,
    has_genres: Signal<bool>,
    has_composers: Signal<bool>,
    editing_categories: RwSignal<bool>,
    on_toggle_category: Callback<LibraryCategory>,
    on_move_category: Callback<(LibraryCategory, i32)>,
    pins: Signal<Vec<MusicPin>>,
    folders: Signal<Vec<MusicPlaylistFolder>>,
    playlists: Signal<Vec<MusicPlaylistSummary>>,
    on_new_playlist: Callback<Option<String>>,
    on_new_smart: Callback<Option<String>>,
    on_new_folder: Callback<Option<String>>,
    on_edit_folder: Callback<MusicPlaylistFolder>,
    on_delete_folder: Callback<MusicPlaylistFolder>,
) -> impl IntoView {
    let app = crate::app();
    let side = library_side();
    let expanded = RwSignal::new(HashSet::<String>::new());
    let open_folder_menu = RwSignal::new(None::<String>);
    let create_menu_open = RwSignal::new(false);
    let create_btn_ref = NodeRef::<leptos::html::Button>::new();
    let create_placement = RwSignal::new(MenuPlacement::default());
    let side_ref = NodeRef::<leptos::html::Aside>::new();

    Effect::new(move |prev: Option<bool>| {
        let open = create_menu_open.get();
        if open && prev != Some(true) {
            if let Some(btn) = create_btn_ref.get_untracked() {
                create_placement.set(menu_placement(&btn));
            }
        }
        open
    });

    // Auto-expand root folders on first load so nested playlists are immediately discoverable.
    let seeded_expand = StoredValue::new(false);
    Effect::new(move |_| {
        let flds = folders.get();
        if !flds.is_empty() && !seeded_expand.get_value() {
            seeded_expand.set_value(true);
            expanded.set(flds.into_iter().map(|f| f.id).collect());
        }
    });

    // The list ends at the player wherever the page is scrolled to.
    let side_top = RwSignal::new(None::<i32>);
    let measure_top = move || {
        if let Some(el) = side_ref.try_get_untracked().flatten() {
            let top = el.get_bounding_client_rect().top().max(0.0).round() as i32;
            if side_top.try_get_untracked().flatten() != Some(top) {
                let _ = side_top.try_set(Some(top));
            }
        }
    };
    let page_scroll = StoredValue::new_local(None::<gloo_events::EventListener>);
    let resized = window_event_listener(leptos::ev::resize, move |_| measure_top());
    on_cleanup(move || resized.remove());

    // Every library page draws the list anew; it stays where it was scrolled to.
    Effect::new(move |_| {
        if let Some(el) = side_ref.get() {
            if let Some(page) = document().get_element_by_id("main-content") {
                page_scroll.set_value(Some(gloo_events::EventListener::new(
                    &page,
                    "scroll",
                    move |_| measure_top(),
                )));
            }
            request_animation_frame(move || {
                measure_top();
                if let Some(top) = side.scroll_top.try_get_value() {
                    el.set_scroll_top(top);
                }
            });
        }
    });

    // The open page is always marked in view, once its row is there.
    let shown_row = StoredValue::new(None::<String>);
    Effect::new(move |_| {
        let open = active_playlist_id
            .get()
            .unwrap_or_else(|| active_section.get());
        playlists.track();
        folders.track();
        expanded.track();
        if shown_row.with_value(|row| row.as_deref() == Some(open.as_str())) {
            return;
        }
        request_animation_frame(move || {
            // After the frame that sets the height and the old scroll position.
            request_animation_frame(move || {
                let Some(list) = side_ref.try_get_untracked().flatten() else {
                    return;
                };
                let Ok(Some(row)) = list.query_selector("[aria-current='page']") else {
                    return;
                };
                let _ = shown_row.try_set_value(Some(open));
                let (view, row) = (
                    list.get_bounding_client_rect(),
                    row.get_bounding_client_rect(),
                );
                let hidden_below = row.bottom() + 24.0 - view.bottom();
                let hidden_above = view.top() + 24.0 - row.top();
                let by = if hidden_below > 0.0 {
                    hidden_below
                } else if hidden_above > 0.0 && list.scroll_top() > 0 {
                    -hidden_above
                } else {
                    return;
                };
                list.set_scroll_top(list.scroll_top() + by.ceil() as i32);
            });
        });
    });

    view! {
        <aside
            node_ref=side_ref
            class="mu-lib-sidebar"
            style:--mu-side-top=move || side_top.get().map(|top| format!("{top}px"))
            on:scroll=move |_| {
                if let Some(el) = side_ref.get_untracked() {
                    side.scroll_top.set_value(el.scroll_top());
                }
            }
            aria-label="Music Library navigation"
        >
            // Library categories (editable!)
            <div class="mu-lib-side-group">
                <div class="mu-lib-side-head">
                    <span class="mu-lib-side-label">"Library"</span>
                    <button
                        type="button"
                        class="mu-lib-side-action"
                        on:click=move |_| editing_categories.update(|v| *v = !*v)
                    >
                        {move || if editing_categories.get() { "Done" } else { "Edit" }}
                    </button>
                </div>
                <div class="mu-lib-side-list" role="navigation" aria-label="Library categories">
                    {move || {
                        let edit_mode = editing_categories.get();
                        let cur_sec = active_section.get();
                        let on_playlist_page = active_playlist_id.with(Option::is_some);
                        let raw_list = categories.get();
                        let (genres, composers) = (has_genres.get(), has_composers.get());
                        let settled = edit_mode || side.kinds_settled.get();
                        let list = filter_available_categories(
                            &raw_list,
                            genres || !settled,
                            composers || !settled,
                            &cur_sec,
                        );
                        let total = list.len();
                        list.into_iter().enumerate().filter(|(_, (_, vis))| edit_mode || *vis).map(|(idx, (cat, visible))| {
                            let is_active = !on_playlist_page && cur_sec == cat.key();
                            if edit_mode {
                                view! {
                                    <div class="mu-lib-side-edit-row">
                                        <label class="mu-checkbox-label mu-lib-side-edit-check">
                                            <input
                                                type="checkbox"
                                                prop:checked=visible
                                                on:change=move |_| on_toggle_category.run(cat)
                                            />
                                            <Icon name=cat.icon() class="af-icon--sm" />
                                            <span>{cat.label()}</span>
                                        </label>
                                        <span class="mu-lib-side-edit-arrows">
                                            <button
                                                type="button"
                                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                                data-variant="ghost"
                                                aria-label=format!("Move {} up", cat.label())
                                                disabled=idx == 0
                                                on:click=move |_| on_move_category.run((cat, -1))
                                            >
                                                <Icon name=IconName::ArrowUp class="af-icon--sm" />
                                            </button>
                                            <button
                                                type="button"
                                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                                data-variant="ghost"
                                                aria-label=format!("Move {} down", cat.label())
                                                disabled={idx + 1 >= total}
                                                on:click=move |_| on_move_category.run((cat, 1))
                                            >
                                                <Icon name=IconName::ArrowDown class="af-icon--sm" />
                                            </button>
                                        </span>
                                    </div>
                                }.into_any()
                            } else {
                                view! {
                                    <button
                                        type="button"
                                        class=if is_active {
                                            "mu-lib-side-item mu-lib-side-item--active"
                                        } else {
                                            "mu-lib-side-item"
                                        }
                                        aria-current=is_active.then_some("page")
                                        on:click=move |_| app.navigate(cat.path())
                                    >
                                        <Icon name=cat.icon() class="af-icon--sm mu-lib-side-icon" />
                                        <span class="mu-lib-side-item-title">{cat.label()}</span>
                                    </button>
                                }.into_any()
                            }
                        }).collect_view()
                    }}
                </div>
            </div>

            // Pinned quick access
            {move || {
                let pin_list = pins.get();
                let pls = playlists.get();
                (!pin_list.is_empty()).then(|| view! {
                    <div class="mu-lib-side-group">
                        <div class="mu-lib-side-head">
                            <span class="mu-lib-side-label">"Pinned"</span>
                        </div>
                        <div class="mu-lib-side-list">
                            {pin_list.into_iter().map(|pin| {
                                let href = pin_href(&pin);
                                let shape = if pin.kind == MusicPinKind::Artist {
                                    MusicArtworkShape::Circle
                                } else {
                                    MusicArtworkShape::Square
                                };
                                let tiles = if pin.kind == MusicPinKind::Playlist {
                                    pls.iter()
                                        .find(|p| p.id == pin.target_id)
                                        .map(|p| p.cover_arts.clone())
                                        .unwrap_or_default()
                                } else {
                                    Vec::new()
                                };
                                let current = pin_is_current(&pin);
                                view! {
                                    <button
                                        type="button"
                                        class="mu-lib-side-item mu-lib-side-pin"
                                        class=("mu-br-card--active", move || current.get())
                                        on:click=move |_| app.navigate(&href)
                                    >
                                        <MusicArtwork
                                            art=pin.art.clone()
                                            tiles=tiles
                                            alt=pin.title.clone()
                                            size=24
                                            shape=shape
                                            thumb=true
                                        />
                                        <span class="mu-lib-side-item-title">{pin.title}</span>
                                        <PinPlayingMark current=current />
                                    </button>
                                }
                            }).collect_view()}
                        </div>
                    </div>
                })
            }}

            // Playlists & Nested Folders tree
            <div class="mu-lib-side-group">
                <div class="mu-lib-side-head">
                    <span class="mu-lib-side-label">"Playlists"</span>
                    <div class="mu-menu-wrap" data-mu-create-menu="1" data-mu-track-menu="1">
                        <button
                            node_ref=create_btn_ref
                            type="button"
                            class="af-v2-icon-btn af-v2-icon-btn--sm"
                            data-variant="ghost"
                            aria-haspopup="menu"
                            aria-expanded=move || create_menu_open.get().to_string()
                            aria-label="Create playlist or folder"
                            on:click=move |ev| {
                                ev.stop_propagation();
                                open_folder_menu.set(None);
                                create_menu_open.update(|v| *v = !*v);
                            }
                            on:keydown=move |ev| {
                                if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp")
                                    && !create_menu_open.get_untracked()
                                {
                                    ev.prevent_default();
                                    ev.stop_propagation();
                                    open_folder_menu.set(None);
                                    create_menu_open.set(true);
                                }
                            }
                        >
                            <Icon name=IconName::Plus class="af-icon--sm" />
                        </button>
                        <Show when=move || create_menu_open.get()>
                            <MenuSheetPortal
                                placement=create_placement.into()
                                trigger_ref=create_btn_ref
                                title="Playlists"
                                aria_label="Create playlist or folder"
                                menu_class="mu-head-menu"
                                on_close=Callback::new(move |()| {
                                    let _ = create_menu_open.try_set(false);
                                })
                            >
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        create_menu_open.set(false);
                                        on_new_playlist.run(None);
                                    }
                                >
                                    <Icon name=IconName::ListPlus class="af-icon--sm" />
                                    <span>"New Playlist"</span>
                                </button>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        create_menu_open.set(false);
                                        on_new_smart.run(None);
                                    }
                                >
                                    <Icon name=IconName::Sparkles class="af-icon--sm" />
                                    <span>"New Smart Playlist"</span>
                                </button>
                                <button
                                    type="button"
                                    class="mh-menu-item"
                                    role="menuitem"
                                    on:click=move |_| {
                                        create_menu_open.set(false);
                                        on_new_folder.run(None);
                                    }
                                >
                                    <Icon name=IconName::FolderPlus class="af-icon--sm" />
                                    <span>"New Folder"</span>
                                </button>
                            </MenuSheetPortal>
                        </Show>
                    </div>
                </div>

                <div class="mu-lib-side-list">
                    {move || {
                        let pls = playlists.get();
                        // Folders wait for the playlists: until then their counts would say 0.
                        if !side.playlists_settled.get() && pls.is_empty() {
                            return side_bones(6).into_any();
                        }
                        if !side.playlists_loaded.get() && pls.is_empty() {
                            return view! {
                                <p class="mu-lib-side-note">
                                    "Your playlists and pins show here again when McHub is reachable."
                                </p>
                            }
                            .into_any();
                        }
                        let flds = folders.get();
                        let cur_pl = active_playlist_id.get();
                        let exp = expanded.get();
                        let flat_folders = flatten_folder_tree(&flds, &pls);
                        let valid_folder_ids: HashSet<String> =
                            flds.iter().map(|f| f.id.clone()).collect();

                        // Helper: is every ancestor of `folder` expanded?
                        let folder_visible = |f: &MusicPlaylistFolder| -> bool {
                            let mut cur = f.parent_id.as_deref();
                            let mut guard = 0usize;
                            while let Some(pid) = cur {
                                if !valid_folder_ids.contains(pid) || guard > 12 {
                                    break;
                                }
                                if !exp.contains(pid) {
                                    return false;
                                }
                                cur = flds.iter().find(|x| x.id == pid).and_then(|x| x.parent_id.as_deref());
                                guard += 1;
                            }
                            true
                        };

                        let fav_pl = pls.iter().find(|p| p.id == "favorites").cloned();
                        let root_pls: Vec<MusicPlaylistSummary> = pls
                            .iter()
                            .filter(|p| {
                                p.id != "favorites"
                                    && p.folder_id
                                        .as_deref()
                                        .is_none_or(|fid| !valid_folder_ids.contains(fid))
                            })
                            .cloned()
                            .collect();

                        let render_pl_row = move |pl: MusicPlaylistSummary, depth: usize| {
                            let active = cur_pl.as_deref() == Some(pl.id.as_str());
                            let href = format!("/music/playlist/{}", encode_uri_component(&pl.id));
                            let icon = match pl.kind {
                                MusicPlaylistKind::Favorites => IconName::Heart,
                                MusicPlaylistKind::Smart => IconName::Sparkles,
                                _ if pl.collaborative => IconName::Users,
                                _ => IconName::ListMusic,
                            };
                            let indent = 10 + depth * 16;
                            view! {
                                <button
                                    type="button"
                                    class=if active {
                                        "mu-lib-side-item mu-lib-side-item--active"
                                    } else {
                                        "mu-lib-side-item"
                                    }
                                    style:padding-left=format!("{indent}px")
                                    aria-current=active.then_some("page")
                                    on:click=move |_| app.navigate(&href)
                                >
                                    <Icon name=icon class="af-icon--sm mu-lib-side-icon" />
                                    <span class="mu-lib-side-item-title">{pl.title}</span>
                                    <span class="mu-lib-side-count">{pl.track_count}</span>
                                </button>
                            }
                        };

                        view! {
                            <>
                                {fav_pl.map(|p| render_pl_row(p, 0))}

                                {flat_folders.into_iter().filter(|row| folder_visible(&row.folder)).map(|row| {
                                    let f = row.folder.clone();
                                    let fid = f.id.clone();
                                    let fid_toggle = fid.clone();
                                    let is_open = exp.contains(&fid);
                                    let indent = 10 + row.depth * 16;
                                    let folder_pls: Vec<MusicPlaylistSummary> = if is_open {
                                        pls.iter()
                                            .filter(|p| p.folder_id.as_deref() == Some(fid.as_str()))
                                            .cloned()
                                            .collect()
                                    } else {
                                        Vec::new()
                                    };

                                    view! {
                                        <>
                                            <div
                                                class="mu-lib-fld-row"
                                                style:padding-left=format!("{indent}px")
                                            >
                                                <button
                                                    type="button"
                                                    class="mu-lib-fld-toggle"
                                                    aria-expanded=is_open.to_string()
                                                    on:click=move |_| {
                                                        expanded.update(|set| {
                                                            if !set.remove(&fid_toggle) {
                                                                set.insert(fid_toggle.clone());
                                                            }
                                                        });
                                                    }
                                                >
                                                    <Icon name=IconName::Folder class="af-icon--sm mu-lib-side-icon" />
                                                    <span class="mu-lib-side-item-title">{f.title.clone()}</span>
                                                    <Icon
                                                        name=if is_open { IconName::ChevronDown } else { IconName::ChevronRight }
                                                        class="af-icon--sm mu-lib-fld-chevron"
                                                    />
                                                    <span class="mu-lib-side-count">{row.total_playlist_count}</span>
                                                </button>
                                                <SidebarFolderOverflowMenu
                                                    folder=f
                                                    open_folder_menu=open_folder_menu
                                                    create_menu_open=create_menu_open
                                                    on_new_playlist=on_new_playlist
                                                    on_new_smart=on_new_smart
                                                    on_new_folder=on_new_folder
                                                    on_edit_folder=on_edit_folder
                                                    on_delete_folder=on_delete_folder
                                                />
                                            </div>
                                            {folder_pls.into_iter().map(|p| render_pl_row(p, row.depth + 1)).collect_view()}
                                        </>
                                    }
                                }).collect_view()}

                                {root_pls.into_iter().map(|p| render_pl_row(p, 0)).collect_view()}
                            </>
                        }.into_any()
                    }}
                </div>
            </div>
        </aside>
    }
}

/// The "…" menu in the header of playlists, library albums and library artists. Same menu as on
/// songs: a popover on wide screens and a bottom sheet on phones.
#[component]
pub fn HeaderOverflowMenu(
    open: RwSignal<bool>,
    trigger_ref: NodeRef<leptos::html::Button>,
    /// Name of the playlist, album or artist the menu belongs to.
    #[prop(into)]
    title: String,
    #[prop(into)] menu_label: String,
    #[prop(optional)] busy: Option<Signal<bool>>,
    children: ChildrenFn,
) -> impl IntoView {
    let placement = RwSignal::new(MenuPlacement::default());
    let label = format!("More actions for {title}");
    let title_stored = StoredValue::new(title);
    let menu_label_stored = StoredValue::new(menu_label);
    let children_stored = StoredValue::new(children);

    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            if let Some(btn) = trigger_ref.get_untracked() {
                placement.set(menu_placement(&btn));
            }
        }
        is_open
    });

    view! {
        <div class="mu-menu-wrap mu-head-menu-wrap" data-mu-track-menu="1" data-mu-head-menu="1">
            <button
                node_ref=trigger_ref
                type="button"
                class="af-v2-icon-btn mu-head-more-btn"
                data-variant="ghost"
                aria-haspopup="menu"
                aria-expanded=move || open.get().to_string()
                aria-busy=move || busy.is_some_and(|b| b.get()).to_string()
                aria-label=label
                on:click=move |ev| {
                    ev.stop_propagation();
                    if open.get_untracked() {
                        let _ = open.try_set(false);
                    } else {
                        open.set(true);
                    }
                }
                on:keydown=move |ev| {
                    if matches!(ev.key().as_str(), "ArrowDown" | "ArrowUp") && !open.get_untracked() {
                        ev.prevent_default();
                        ev.stop_propagation();
                        open.set(true);
                    }
                }
            >
                <Icon name=IconName::MoreHorizontal class="af-icon--sm" />
            </button>

            <Show when=move || open.get()>
                <MenuSheetPortal
                    placement=placement.into()
                    trigger_ref=trigger_ref
                    title=title_stored.get_value()
                    aria_label=menu_label_stored.get_value()
                    menu_class="mu-head-menu"
                    on_close=Callback::new(move |()| {
                        let _ = open.try_set(false);
                    })
                >
                    {move || children_stored.with_value(|c| c())}
                </MenuSheetPortal>
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_folder(id: &str, parent: Option<&str>, title: &str, sort: i64) -> MusicPlaylistFolder {
        MusicPlaylistFolder {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            title: title.to_string(),
            sort_key: sort,
            playlist_count: 0,
        }
    }

    fn mk_pl(id: &str, folder: Option<&str>) -> MusicPlaylistSummary {
        MusicPlaylistSummary {
            id: id.to_string(),
            title: id.to_string(),
            folder_id: folder.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn folder_tree_prevents_cycles_and_enforces_max_depth() {
        let flds = vec![
            mk_folder("f1", None, "Moods", 1),
            mk_folder("f2", Some("f1"), "Night", 2),
            mk_folder("f3", Some("f2"), "Deep", 3),
        ];
        assert_eq!(folder_depth(&flds, "f1"), 1);
        assert_eq!(folder_depth(&flds, "f3"), 3);
        assert_eq!(folder_subtree_height(&flds, "f1"), 3);
        assert!(!can_place_in_folder(&flds, Some("f1"), "f1"));
        assert!(!can_place_in_folder(&flds, Some("f1"), "f3"));
        assert!(can_place_in_folder(&flds, Some("f3"), "f1"));
    }

    #[test]
    fn flatten_folder_tree_and_delete_impact_count_nested_playlists() {
        let flds = vec![
            mk_folder("f1", None, "Moods", 1),
            mk_folder("f2", Some("f1"), "Night", 2),
        ];
        let pls = vec![mk_pl("p1", Some("f1")), mk_pl("p2", Some("f2"))];
        let flat = flatten_folder_tree(&flds, &pls);
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0].folder.id, "f1");
        assert_eq!(flat[0].depth, 0);
        assert_eq!(flat[0].direct_playlist_count, 1);
        assert_eq!(flat[0].total_playlist_count, 2);
        assert_eq!(flat[1].folder.id, "f2");
        assert_eq!(flat[1].depth, 1);

        let impact = folder_delete_impact(&flds[1], &flds, &pls);
        assert_eq!(impact.direct_playlists, 1);
        assert_eq!(impact.direct_subfolders, 0);
        assert_eq!(impact.destination_label, "folder \"Moods\"");
    }

    #[test]
    fn genres_and_composers_hide_when_empty_and_ignore_synthetic_other_bucket() {
        let empty_genres = MusicLibraryPage::<MusicGenreSummary> {
            items: vec![],
            total: 0,
            next_cursor: None,
            buckets: vec![],
        };
        assert!(!has_meaningful_genres(&empty_genres));

        // Server falls back untagged live songs to a single synthetic "Other" genre bucket.
        let other_only = MusicLibraryPage::<MusicGenreSummary> {
            items: vec![MusicGenreSummary {
                name: "Other".to_string(),
                track_count: 42,
                album_count: 5,
                art: None,
            }],
            total: 1,
            next_cursor: None,
            buckets: vec![],
        };
        assert!(!has_meaningful_genres(&other_only));

        let single_real = MusicLibraryPage::<MusicGenreSummary> {
            items: vec![MusicGenreSummary {
                name: "Synthwave".to_string(),
                track_count: 4,
                album_count: 1,
                art: None,
            }],
            total: 1,
            next_cursor: None,
            buckets: vec![],
        };
        assert!(has_meaningful_genres(&single_real));

        let mixed_with_other = MusicLibraryPage::<MusicGenreSummary> {
            items: vec![
                MusicGenreSummary {
                    name: "Other".to_string(),
                    track_count: 40,
                    album_count: 5,
                    art: None,
                },
                MusicGenreSummary {
                    name: "Jazz".to_string(),
                    track_count: 2,
                    album_count: 1,
                    art: None,
                },
            ],
            total: 2,
            next_cursor: None,
            buckets: vec![],
        };
        assert!(has_meaningful_genres(&mixed_with_other));

        let mut cats: Vec<(LibraryCategory, bool)> = LibraryCategory::DEFAULT_ORDER
            .into_iter()
            .map(|c| (c, true))
            .collect();

        // Empty live library: Genres and Composers are hidden.
        let filtered = filter_available_categories(&cats, false, false, "recent");
        assert!(!filtered.iter().any(|(c, _)| *c == LibraryCategory::Genres));
        assert!(!filtered
            .iter()
            .any(|(c, _)| *c == LibraryCategory::Composers));
        assert_eq!(filtered.len(), 6);

        // Moving Compilations up skips over hidden Genres directly past Songs.
        assert!(move_category_in_order(
            &mut cats,
            LibraryCategory::Compilations,
            -1,
            false,
            false,
            "recent"
        ));
        let after_move = filter_available_categories(&cats, false, false, "recent");
        let comp_pos = after_move
            .iter()
            .position(|(c, _)| *c == LibraryCategory::Compilations)
            .unwrap();
        let songs_pos = after_move
            .iter()
            .position(|(c, _)| *c == LibraryCategory::Songs)
            .unwrap();
        assert_eq!(comp_pos + 1, songs_pos);

        // Direct visit to /music/library/genres keeps Genres visible as active section.
        let direct_genres = filter_available_categories(&cats, false, false, "genres");
        assert!(direct_genres
            .iter()
            .any(|(c, _)| *c == LibraryCategory::Genres));
        assert!(!direct_genres
            .iter()
            .any(|(c, _)| *c == LibraryCategory::Composers));

        // When both have content, all 8 categories appear.
        let all_present = filter_available_categories(&cats, true, true, "recent");
        assert_eq!(all_present.len(), 8);
    }
}
