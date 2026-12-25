//! Smart playlist rule builder modal with live debounced SQL preview
//! (`POST /api/hub/music/smart/preview`).

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicCreatePlaylistRequest, MusicLibraryPage, MusicPlaylistFolder, MusicPlaylistKind,
    MusicPlaylistSummary, MusicSmartField, MusicSmartOp, MusicSmartRule, MusicSmartRules,
    MusicSort, MusicTrack, MusicUpdatePlaylistRequest, SortDir,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_patch, api_post, encode_uri_component};
use crate::components::Callout;
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};
use crate::music::components::{
    format_duration_ms, ExplicitBadge, MusicArtwork, MusicArtworkShape,
};

pub const SMART_MAX_RULES: usize = 50;
pub const SMART_MAX_LIMIT: u32 = 1_000;

/// Target mode for `<SmartPlaylistModal />`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmartEditorTarget {
    Create {
        default_folder_id: Option<String>,
    },
    Edit {
        playlist: Box<MusicPlaylistSummary>,
        rules: MusicSmartRules,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmartFieldKind {
    Text,
    Int,
    Rating,
    Duration,
    Date,
    Bool,
    Playlist,
}

pub fn field_kind(field: MusicSmartField) -> SmartFieldKind {
    match field {
        MusicSmartField::Title
        | MusicSmartField::Artist
        | MusicSmartField::Album
        | MusicSmartField::Genre => SmartFieldKind::Text,
        MusicSmartField::Year | MusicSmartField::PlayCount | MusicSmartField::SkipCount => {
            SmartFieldKind::Int
        }
        MusicSmartField::Rating => SmartFieldKind::Rating,
        MusicSmartField::DurationMs => SmartFieldKind::Duration,
        MusicSmartField::AddedAt | MusicSmartField::LastPlayedAt => SmartFieldKind::Date,
        MusicSmartField::Favorite | MusicSmartField::Explicit => SmartFieldKind::Bool,
        MusicSmartField::InPlaylist => SmartFieldKind::Playlist,
    }
}

pub const ALL_SMART_FIELDS: [MusicSmartField; 14] = [
    MusicSmartField::Title,
    MusicSmartField::Artist,
    MusicSmartField::Album,
    MusicSmartField::Genre,
    MusicSmartField::Year,
    MusicSmartField::AddedAt,
    MusicSmartField::LastPlayedAt,
    MusicSmartField::PlayCount,
    MusicSmartField::SkipCount,
    MusicSmartField::Favorite,
    MusicSmartField::Rating,
    MusicSmartField::Explicit,
    MusicSmartField::DurationMs,
    MusicSmartField::InPlaylist,
];

pub fn smart_field_key(field: MusicSmartField) -> &'static str {
    match field {
        MusicSmartField::Title => "title",
        MusicSmartField::Artist => "artist",
        MusicSmartField::Album => "album",
        MusicSmartField::Genre => "genre",
        MusicSmartField::Year => "year",
        MusicSmartField::AddedAt => "added_at",
        MusicSmartField::LastPlayedAt => "last_played_at",
        MusicSmartField::PlayCount => "play_count",
        MusicSmartField::SkipCount => "skip_count",
        MusicSmartField::Favorite => "favorite",
        MusicSmartField::Rating => "rating",
        MusicSmartField::Explicit => "explicit",
        MusicSmartField::DurationMs => "duration_ms",
        MusicSmartField::InPlaylist => "in_playlist",
    }
}

pub fn parse_smart_field(raw: &str) -> MusicSmartField {
    match raw {
        "artist" => MusicSmartField::Artist,
        "album" => MusicSmartField::Album,
        "genre" => MusicSmartField::Genre,
        "year" => MusicSmartField::Year,
        "added_at" => MusicSmartField::AddedAt,
        "last_played_at" => MusicSmartField::LastPlayedAt,
        "play_count" => MusicSmartField::PlayCount,
        "skip_count" => MusicSmartField::SkipCount,
        "favorite" => MusicSmartField::Favorite,
        "rating" => MusicSmartField::Rating,
        "explicit" => MusicSmartField::Explicit,
        "duration_ms" => MusicSmartField::DurationMs,
        "in_playlist" => MusicSmartField::InPlaylist,
        _ => MusicSmartField::Title,
    }
}

pub fn smart_field_label(field: MusicSmartField) -> &'static str {
    match field {
        MusicSmartField::Title => "Title",
        MusicSmartField::Artist => "Artist",
        MusicSmartField::Album => "Album",
        MusicSmartField::Genre => "Genre",
        MusicSmartField::Year => "Year",
        MusicSmartField::AddedAt => "Date Added",
        MusicSmartField::LastPlayedAt => "Last Played",
        MusicSmartField::PlayCount => "Plays",
        MusicSmartField::SkipCount => "Skips",
        MusicSmartField::Favorite => "Favorite",
        MusicSmartField::Rating => "Rating",
        MusicSmartField::Explicit => "Explicit",
        MusicSmartField::DurationMs => "Duration (sec)",
        MusicSmartField::InPlaylist => "Playlist",
    }
}

/// Returns the exact valid operators accepted by `mchub-server/src/music/smart.rs` for `field`.
pub fn valid_ops_for_field(field: MusicSmartField) -> &'static [MusicSmartOp] {
    match field_kind(field) {
        SmartFieldKind::Text => &[
            MusicSmartOp::Contains,
            MusicSmartOp::NotContains,
            MusicSmartOp::Is,
            MusicSmartOp::IsNot,
        ],
        SmartFieldKind::Int | SmartFieldKind::Rating | SmartFieldKind::Duration => &[
            MusicSmartOp::Gt,
            MusicSmartOp::Lt,
            MusicSmartOp::Is,
            MusicSmartOp::IsNot,
        ],
        SmartFieldKind::Date => &[
            MusicSmartOp::InLastDays,
            MusicSmartOp::NotInLastDays,
            MusicSmartOp::Gt,
            MusicSmartOp::Lt,
            MusicSmartOp::Is,
            MusicSmartOp::IsNot,
        ],
        SmartFieldKind::Bool => &[MusicSmartOp::IsTrue, MusicSmartOp::IsFalse],
        SmartFieldKind::Playlist => &[MusicSmartOp::Is, MusicSmartOp::IsNot],
    }
}

pub fn smart_op_key(op: MusicSmartOp) -> &'static str {
    match op {
        MusicSmartOp::Contains => "contains",
        MusicSmartOp::NotContains => "not_contains",
        MusicSmartOp::Is => "is",
        MusicSmartOp::IsNot => "is_not",
        MusicSmartOp::Gt => "gt",
        MusicSmartOp::Lt => "lt",
        MusicSmartOp::InLastDays => "in_last_days",
        MusicSmartOp::NotInLastDays => "not_in_last_days",
        MusicSmartOp::IsTrue => "is_true",
        MusicSmartOp::IsFalse => "is_false",
    }
}

pub fn parse_smart_op(raw: &str) -> MusicSmartOp {
    match raw {
        "not_contains" => MusicSmartOp::NotContains,
        "is" => MusicSmartOp::Is,
        "is_not" => MusicSmartOp::IsNot,
        "gt" => MusicSmartOp::Gt,
        "lt" => MusicSmartOp::Lt,
        "in_last_days" => MusicSmartOp::InLastDays,
        "not_in_last_days" => MusicSmartOp::NotInLastDays,
        "is_true" => MusicSmartOp::IsTrue,
        "is_false" => MusicSmartOp::IsFalse,
        _ => MusicSmartOp::Contains,
    }
}

pub fn smart_op_label(field: MusicSmartField, op: MusicSmartOp) -> &'static str {
    match (field_kind(field), op) {
        (_, MusicSmartOp::Contains) => "contains",
        (_, MusicSmartOp::NotContains) => "does not contain",
        (SmartFieldKind::Date, MusicSmartOp::Gt) => "is after",
        (SmartFieldKind::Date, MusicSmartOp::Lt) => "is before",
        (_, MusicSmartOp::Gt) => "is greater than",
        (_, MusicSmartOp::Lt) => "is less than",
        (_, MusicSmartOp::InLastDays) => "in the last (days)",
        (_, MusicSmartOp::NotInLastDays) => "not in the last (days)",
        (_, MusicSmartOp::IsTrue) => "is on",
        (_, MusicSmartOp::IsFalse) => "is off",
        (SmartFieldKind::Playlist, MusicSmartOp::Is) => "includes",
        (SmartFieldKind::Playlist, MusicSmartOp::IsNot) => "excludes",
        (_, MusicSmartOp::Is) => "is",
        (_, MusicSmartOp::IsNot) => "is not",
    }
}

/// Coerces a rule's operator and default value when its field changes so the rule always
/// satisfies server validation immediately.
pub fn coerce_rule_for_field(rule: &mut MusicSmartRule, new_field: MusicSmartField) {
    rule.field = new_field;
    let ops = valid_ops_for_field(new_field);
    if !ops.contains(&rule.op) {
        rule.op = ops[0];
    }
    rule.value = match field_kind(new_field) {
        SmartFieldKind::Text => String::new(),
        SmartFieldKind::Int => match new_field {
            MusicSmartField::Year => "2024".to_string(),
            _ => "5".to_string(),
        },
        SmartFieldKind::Rating => "4".to_string(),
        SmartFieldKind::Duration => "180000".to_string(),
        SmartFieldKind::Date => match rule.op {
            MusicSmartOp::InLastDays | MusicSmartOp::NotInLastDays => "30".to_string(),
            _ => "2026-01-01".to_string(),
        },
        SmartFieldKind::Bool => "true".to_string(),
        SmartFieldKind::Playlist => "favorites".to_string(),
    };
}

/// Converts a user-entered seconds string to canonical milliseconds string for `DurationMs`.
pub fn duration_secs_to_ms_str(secs_raw: &str) -> String {
    let trimmed = secs_raw.trim();
    match trimmed.parse::<u64>() {
        Ok(secs) => secs.saturating_mul(1000).min(86_400_000).to_string(),
        Err(_) => "0".to_string(),
    }
}

/// Converts stored `DurationMs` string to whole seconds for display in the rule input.
pub fn duration_ms_str_to_secs(ms_raw: &str) -> String {
    match ms_raw.trim().parse::<u64>() {
        Ok(ms) => (ms / 1000).to_string(),
        Err(_) => "180".to_string(),
    }
}

pub fn smart_preset_rules(preset: &str) -> (&'static str, MusicSmartRules) {
    match preset {
        "recent_30d" => (
            "Added Last 30 Days",
            MusicSmartRules {
                match_all: true,
                rules: vec![MusicSmartRule {
                    field: MusicSmartField::AddedAt,
                    op: MusicSmartOp::InLastDays,
                    value: "30".to_string(),
                }],
                limit: Some(50),
                sort: MusicSort::RecentlyAdded,
                dir: SortDir::Desc,
                live: true,
            },
        ),
        "unplayed" => (
            "Unplayed Discoveries",
            MusicSmartRules {
                match_all: true,
                rules: vec![MusicSmartRule {
                    field: MusicSmartField::PlayCount,
                    op: MusicSmartOp::Is,
                    value: "0".to_string(),
                }],
                limit: Some(50),
                sort: MusicSort::RecentlyAdded,
                dir: SortDir::Desc,
                live: true,
            },
        ),
        "heavy_rotation" => (
            "Most Played",
            MusicSmartRules {
                match_all: true,
                rules: vec![MusicSmartRule {
                    field: MusicSmartField::PlayCount,
                    op: MusicSmartOp::Gt,
                    value: "5".to_string(),
                }],
                limit: Some(25),
                sort: MusicSort::Plays,
                dir: SortDir::Desc,
                live: true,
            },
        ),
        _ => (
            "Top Rated Favorites",
            MusicSmartRules {
                match_all: true,
                rules: vec![
                    MusicSmartRule {
                        field: MusicSmartField::Favorite,
                        op: MusicSmartOp::IsTrue,
                        value: "true".to_string(),
                    },
                    MusicSmartRule {
                        field: MusicSmartField::Rating,
                        op: MusicSmartOp::Gt,
                        value: "3".to_string(),
                    },
                ],
                limit: Some(50),
                sort: MusicSort::Plays,
                dir: SortDir::Desc,
                live: true,
            },
        ),
    }
}

#[derive(Clone, Debug)]
struct IndexedRule {
    id: u64,
    rule: MusicSmartRule,
}

const SORT_OPTIONS: [(MusicSort, &str); 9] = [
    (MusicSort::RecentlyAdded, "Date Added"),
    (MusicSort::Title, "Title"),
    (MusicSort::Artist, "Artist"),
    (MusicSort::Album, "Album"),
    (MusicSort::Plays, "Plays"),
    (MusicSort::Rating, "Rating"),
    (MusicSort::RecentlyPlayed, "Last Played"),
    (MusicSort::Year, "Year"),
    (MusicSort::Duration, "Duration"),
];

#[component]
pub fn SmartPlaylistModal(
    target: RwSignal<Option<SmartEditorTarget>>,
    folders: Signal<Vec<MusicPlaylistFolder>>,
    playlists: Signal<Vec<MusicPlaylistSummary>>,
    on_saved: Callback<MusicPlaylistSummary>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);

    let title = RwSignal::new(String::new());
    let description = RwSignal::new(String::new());
    let folder_id = RwSignal::new(String::new());
    let match_all = RwSignal::new(true);
    let rows = RwSignal::new(Vec::<IndexedRule>::new());
    let next_row_id = StoredValue::new(1u64);
    let limit_enabled = RwSignal::new(true);
    let limit_val = RwSignal::new("50".to_string());
    let sort = RwSignal::new(MusicSort::RecentlyAdded);
    let dir = RwSignal::new(SortDir::Desc);
    let live = RwSignal::new(true);

    let preview_data = RwSignal::new(None::<Result<MusicLibraryPage<MusicTrack>, String>>);
    let preview_loading = RwSignal::new(false);
    let preview_seq = StoredValue::new(0u64);
    let saving = RwSignal::new(false);
    let save_err = RwSignal::new(None::<String>);

    let alloc_row = move |rule: MusicSmartRule| -> IndexedRule {
        let id = next_row_id
            .try_update_value(|n| {
                let cur = *n;
                *n = n.saturating_add(1);
                cur
            })
            .unwrap_or(1);
        IndexedRule { id, rule }
    };

    // Hydrate editor whenever opened.
    Effect::new(move |_| {
        let Some(t) = target.get() else {
            return;
        };
        save_err.set(None);
        preview_data.set(None);
        match t {
            SmartEditorTarget::Create { default_folder_id } => {
                title.set(String::new());
                description.set(String::new());
                folder_id.set(default_folder_id.unwrap_or_default());
                match_all.set(true);
                rows.set(vec![alloc_row(MusicSmartRule {
                    field: MusicSmartField::Favorite,
                    op: MusicSmartOp::IsTrue,
                    value: "true".to_string(),
                })]);
                limit_enabled.set(true);
                limit_val.set("50".to_string());
                sort.set(MusicSort::RecentlyAdded);
                dir.set(SortDir::Desc);
                live.set(true);
            }
            SmartEditorTarget::Edit { playlist, rules } => {
                let playlist = *playlist;
                title.set(playlist.title);
                description.set(playlist.description);
                folder_id.set(playlist.folder_id.unwrap_or_default());
                match_all.set(rules.match_all);
                let seeded: Vec<IndexedRule> = if rules.rules.is_empty() {
                    vec![alloc_row(MusicSmartRule {
                        field: MusicSmartField::Favorite,
                        op: MusicSmartOp::IsTrue,
                        value: "true".to_string(),
                    })]
                } else {
                    rules.rules.into_iter().map(alloc_row).collect()
                };
                rows.set(seeded);
                limit_enabled.set(rules.limit.is_some());
                limit_val.set(rules.limit.unwrap_or(50).to_string());
                sort.set(rules.sort);
                dir.set(rules.dir);
                live.set(rules.live);
            }
        }
    });

    let build_rules = move || -> Result<MusicSmartRules, String> {
        let limit = if limit_enabled.get() {
            let parsed = limit_val
                .get()
                .trim()
                .parse::<u32>()
                .map_err(|_| format!("Limit must be between 1 and {SMART_MAX_LIMIT}."))?;
            if parsed == 0 || parsed > SMART_MAX_LIMIT {
                return Err(format!("Limit must be between 1 and {SMART_MAX_LIMIT}."));
            }
            Some(parsed)
        } else {
            None
        };
        let compiled_rules: Vec<MusicSmartRule> = rows.get().into_iter().map(|r| r.rule).collect();
        Ok(MusicSmartRules {
            match_all: match_all.get(),
            rules: compiled_rules,
            limit,
            sort: sort.get(),
            dir: dir.get(),
            live: live.get(),
        })
    };

    // Debounced live preview whenever rules change while modal is open.
    Effect::new(move |_| {
        if target.with(Option::is_none) {
            return;
        }
        let built = build_rules();
        let seq = preview_seq
            .try_update_value(|s| {
                *s = s.wrapping_add(1);
                *s
            })
            .unwrap_or(1);

        match built {
            Err(msg) => {
                preview_loading.set(false);
                preview_data.set(Some(Err(msg)));
            }
            Ok(rules) => {
                preview_loading.set(true);
                spawn_local(async move {
                    TimeoutFuture::new(280).await;
                    if preview_seq.try_get_value() != Some(seq)
                        || target.try_with_untracked(Option::is_none).unwrap_or(true)
                    {
                        return;
                    }
                    let res = api_post::<MusicSmartRules, MusicLibraryPage<MusicTrack>>(
                        "/api/hub/music/smart/preview",
                        &rules,
                    )
                    .await
                    .map_err(|e| e.message);
                    if preview_seq.try_get_value() == Some(seq) {
                        let _ = preview_loading.try_set(false);
                        let _ = preview_data.try_set(Some(res));
                    }
                });
            }
        }
    });

    let close = move || {
        if !saving.get_untracked() {
            target.set(None);
        }
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && target.with_untracked(Option::is_some) && !saving.get_untracked()
        {
            target.set(None);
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
            save_err.set(Some("Enter a name for this smart playlist.".to_string()));
            return;
        }
        let rules = match build_rules() {
            Ok(r) => r,
            Err(e) => {
                save_err.set(Some(e));
                return;
            }
        };
        let Some(cur_target) = target.get_untracked() else {
            return;
        };
        let clean_desc = description.get_untracked().trim().to_string();
        let fld = {
            let f = folder_id.get_untracked();
            (!f.trim().is_empty()).then_some(f)
        };
        saving.set(true);
        save_err.set(None);
        spawn_local(async move {
            let res = match cur_target {
                SmartEditorTarget::Create { .. } => {
                    api_post::<MusicCreatePlaylistRequest, MusicPlaylistSummary>(
                        "/api/hub/music/playlists",
                        &MusicCreatePlaylistRequest {
                            title: clean_title,
                            description: clean_desc,
                            kind: MusicPlaylistKind::Smart,
                            folder_id: fld,
                            collaborative: false,
                            rules: Some(rules),
                            track_refs: Vec::new(),
                        },
                    )
                    .await
                }
                SmartEditorTarget::Edit { playlist, .. } => {
                    let url = format!(
                        "/api/hub/music/playlists/{}",
                        encode_uri_component(&playlist.id)
                    );
                    api_patch::<MusicUpdatePlaylistRequest, MusicPlaylistSummary>(
                        &url,
                        &MusicUpdatePlaylistRequest {
                            title: Some(clean_title),
                            description: Some(clean_desc),
                            folder_id: Some(fld),
                            collaborative: None,
                            rules: Some(rules),
                        },
                    )
                    .await
                }
            };
            let _ = saving.try_set(false);
            match res {
                Ok(saved) => {
                    app.show_toast("ok", format!("Saved smart playlist \"{}\".", saved.title));
                    let _ = on_saved.try_run(saved);
                    let _ = target.try_set(None);
                }
                Err(e) => {
                    let _ = save_err.try_set(Some(e.message));
                }
            }
        });
    };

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
                    class="mh-modal mu-dlg mu-smart-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-smart-modal-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="mu-smart-modal-title" class="mh-dialog-title">
                                {move || match target.get() {
                                    Some(SmartEditorTarget::Edit { .. }) => "Edit Smart Playlist",
                                    _ => "New Smart Playlist",
                                }}
                            </h2>
                            <p class="mh-dialog-sub">
                                "Fills itself with every song in your library that fits the rules."
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Smart Playlist editor"
                            disabled=move || saving.get()
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <form class="mu-smart-form" on:submit=submit>
                        <div class="mh-dialog-body mu-smart-body">
                            <div class="mu-smart-builder">
                                {move || save_err.get().map(|err| view! {
                                    <Callout tone="bad" title="Could not save smart playlist" body=err />
                                })}

                                <div class="mu-smart-presets">
                                    <span class="mu-field-label"><span>"Start from"</span></span>
                                    <div class="mu-pill-bar">
                                        {[
                                            ("top_rated", "Top Rated Favorites"),
                                            ("recent_30d", "Last 30 Days"),
                                            ("unplayed", "Unplayed"),
                                            ("heavy_rotation", "Most Played"),
                                        ]
                                        .into_iter()
                                        .map(|(key, label)| {
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    on:click=move |_| {
                                                        let (preset_title, preset) = smart_preset_rules(key);
                                                        if title.with_untracked(|t| t.trim().is_empty()) {
                                                            title.set(preset_title.to_string());
                                                        }
                                                        match_all.set(preset.match_all);
                                                        rows.set(preset.rules.into_iter().map(alloc_row).collect());
                                                        limit_enabled.set(preset.limit.is_some());
                                                        limit_val.set(preset.limit.unwrap_or(50).to_string());
                                                        sort.set(preset.sort);
                                                        dir.set(preset.dir);
                                                        live.set(preset.live);
                                                    }
                                                >
                                                    {label}
                                                </button>
                                            }
                                        })
                                        .collect_view()}
                                    </div>
                                </div>

                                <div class="mu-smart-meta-grid">
                                    <label class="af-v2-field">
                                        <span class="mu-field-label"><span>"Name"</span></span>
                                        <input
                                            type="text"
                                            class="af-v2-input"
                                            maxlength="200"
                                            required=true
                                            placeholder="e.g. Late Night 5-Star Synth"
                                            prop:value=move || title.get()
                                            on:input=move |ev| title.set(event_target_value(&ev))
                                        />
                                    </label>

                                    <label class="af-v2-field">
                                        <span class="mu-field-label"><span>"Folder"</span></span>
                                        <select
                                            class="af-v2-select"
                                            prop:value=move || folder_id.get()
                                            on:change=move |ev| folder_id.set(event_target_value(&ev))
                                        >
                                            <option value="">"None (Top level)"</option>
                                            {move || folders.get().into_iter().map(|f| {
                                                let selected = folder_id.get_untracked() == f.id;
                                                view! {
                                                    <option value=f.id selected=selected>{f.title}</option>
                                                }
                                            }).collect_view()}
                                        </select>
                                    </label>
                                </div>

                                <div class="mu-smart-match-bar">
                                    <span class="mu-field-label"><span>"Match"</span></span>
                                    <div class="af-v2-seg" role="group" aria-label="Rule match mode">
                                        <button
                                            type="button"
                                            class=move || {
                                                if match_all.get() {
                                                    "af-v2-seg-btn af-v2-seg-btn--active"
                                                } else {
                                                    "af-v2-seg-btn"
                                                }
                                            }
                                            aria-pressed=move || match_all.get().to_string()
                                            on:click=move |_| match_all.set(true)
                                        >
                                            "All of these rules"
                                        </button>
                                        <button
                                            type="button"
                                            class=move || {
                                                if !match_all.get() {
                                                    "af-v2-seg-btn af-v2-seg-btn--active"
                                                } else {
                                                    "af-v2-seg-btn"
                                                }
                                            }
                                            aria-pressed=move || (!match_all.get()).to_string()
                                            on:click=move |_| match_all.set(false)
                                        >
                                            "Any of these rules"
                                        </button>
                                    </div>
                                </div>

                                <div class="mu-smart-rules-list">
                                    <For
                                        each=move || rows.get()
                                        key=|item| item.id
                                        children=move |item| {
                                            let row_id = item.id;
                                            let current_rule = Memo::new(move |_| {
                                                rows.with(|list| {
                                                    list.iter()
                                                        .find(|r| r.id == row_id)
                                                        .map(|r| r.rule.clone())
                                                        .unwrap_or_default()
                                                })
                                            });
                                            view! {
                                                <div class="mu-smart-rule-row">
                                                    <select
                                                        class="af-v2-select mu-smart-field-sel"
                                                        aria-label="Rule field"
                                                        prop:value=move || smart_field_key(current_rule.get().field)
                                                        on:change=move |ev| {
                                                            let nf = parse_smart_field(&event_target_value(&ev));
                                                            rows.update(|list| {
                                                                if let Some(slot) = list.iter_mut().find(|r| r.id == row_id) {
                                                                    coerce_rule_for_field(&mut slot.rule, nf);
                                                                }
                                                            });
                                                        }
                                                    >
                                                        {ALL_SMART_FIELDS.into_iter().map(|f| view! {
                                                            <option value=smart_field_key(f)>{smart_field_label(f)}</option>
                                                        }).collect_view()}
                                                    </select>

                                                    <select
                                                        class="af-v2-select mu-smart-op-sel"
                                                        aria-label="Rule operator"
                                                        prop:value=move || smart_op_key(current_rule.get().op)
                                                        on:change=move |ev| {
                                                            let nop = parse_smart_op(&event_target_value(&ev));
                                                            rows.update(|list| {
                                                                if let Some(slot) = list.iter_mut().find(|r| r.id == row_id) {
                                                                    slot.rule.op = nop;
                                                                    if field_kind(slot.rule.field) == SmartFieldKind::Date {
                                                                        let is_days = matches!(nop, MusicSmartOp::InLastDays | MusicSmartOp::NotInLastDays);
                                                                        if is_days && slot.rule.value.contains('-') {
                                                                            slot.rule.value = "30".to_string();
                                                                        } else if !is_days && !slot.rule.value.contains('-') {
                                                                            slot.rule.value = "2026-01-01".to_string();
                                                                        }
                                                                    }
                                                                }
                                                            });
                                                        }
                                                    >
                                                        {move || {
                                                            let f = current_rule.get().field;
                                                            valid_ops_for_field(f).iter().copied().map(|op| view! {
                                                                <option value=smart_op_key(op)>{smart_op_label(f, op)}</option>
                                                            }).collect_view()
                                                        }}
                                                    </select>

                                                    <div class="mu-smart-val-wrap">
                                                        {move || {
                                                            let r = current_rule.get();
                                                            match field_kind(r.field) {
                                                                SmartFieldKind::Bool => view! {
                                                                    <span class="mu-smart-no-val">""</span>
                                                                }.into_any(),
                                                                SmartFieldKind::Rating => view! {
                                                                    <select
                                                                        class="af-v2-select"
                                                                        aria-label="Rating value"
                                                                        prop:value=move || current_rule.get().value
                                                                        on:change=move |ev| {
                                                                            let v = event_target_value(&ev);
                                                                            rows.update(|list| {
                                                                                if let Some(slot) = list.iter_mut().find(|x| x.id == row_id) {
                                                                                    slot.rule.value = v;
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        <option value="0">"Unrated (0)"</option>
                                                                        <option value="1">"1 star"</option>
                                                                        <option value="2">"2 stars"</option>
                                                                        <option value="3">"3 stars"</option>
                                                                        <option value="4">"4 stars"</option>
                                                                        <option value="5">"5 stars"</option>
                                                                    </select>
                                                                }.into_any(),
                                                                SmartFieldKind::Playlist => view! {
                                                                    <select
                                                                        class="af-v2-select"
                                                                        aria-label="Playlist target"
                                                                        prop:value=move || current_rule.get().value
                                                                        on:change=move |ev| {
                                                                            let v = event_target_value(&ev);
                                                                            rows.update(|list| {
                                                                                if let Some(slot) = list.iter_mut().find(|x| x.id == row_id) {
                                                                                    slot.rule.value = v;
                                                                                }
                                                                            });
                                                                        }
                                                                    >
                                                                        <option value="favorites">"Favorite Songs"</option>
                                                                        {move || playlists.get().into_iter().filter(|p| p.id != "favorites").map(|p| view! {
                                                                            <option value=p.id>{p.title}</option>
                                                                        }).collect_view()}
                                                                    </select>
                                                                }.into_any(),
                                                                SmartFieldKind::Duration => view! {
                                                                    <input
                                                                        type="number"
                                                                        min="0"
                                                                        max="86400"
                                                                        class="af-v2-input"
                                                                        aria-label="Duration in seconds"
                                                                        placeholder="Seconds (e.g. 180)"
                                                                        prop:value=move || duration_ms_str_to_secs(&current_rule.get().value)
                                                                        on:input=move |ev| {
                                                                            let ms_str = duration_secs_to_ms_str(&event_target_value(&ev));
                                                                            rows.update(|list| {
                                                                                if let Some(slot) = list.iter_mut().find(|x| x.id == row_id) {
                                                                                    slot.rule.value = ms_str;
                                                                                }
                                                                            });
                                                                        }
                                                                    />
                                                                }.into_any(),
                                                                SmartFieldKind::Date => {
                                                                    let is_days = matches!(
                                                                        r.op,
                                                                        MusicSmartOp::InLastDays | MusicSmartOp::NotInLastDays
                                                                    );
                                                                    if is_days {
                                                                        view! {
                                                                            <input
                                                                                type="number"
                                                                                min="0"
                                                                                max="36500"
                                                                                class="af-v2-input"
                                                                                aria-label="Number of days"
                                                                                placeholder="30"
                                                                                prop:value=move || current_rule.get().value
                                                                                on:input=move |ev| {
                                                                                    let v = event_target_value(&ev);
                                                                                    rows.update(|list| {
                                                                                        if let Some(slot) = list.iter_mut().find(|x| x.id == row_id) {
                                                                                            slot.rule.value = v;
                                                                                        }
                                                                                    });
                                                                                }
                                                                            />
                                                                        }.into_any()
                                                                    } else {
                                                                        view! {
                                                                            <input
                                                                                type="date"
                                                                                class="af-v2-input"
                                                                                aria-label="Date"
                                                                                prop:value=move || current_rule.get().value
                                                                                on:input=move |ev| {
                                                                                    let v = event_target_value(&ev);
                                                                                    rows.update(|list| {
                                                                                        if let Some(slot) = list.iter_mut().find(|x| x.id == row_id) {
                                                                                            slot.rule.value = v;
                                                                                        }
                                                                                    });
                                                                                }
                                                                            />
                                                                        }.into_any()
                                                                    }
                                                                }
                                                                SmartFieldKind::Int => view! {
                                                                    <input
                                                                        type="number"
                                                                        min="0"
                                                                        class="af-v2-input"
                                                                        aria-label="Numeric value"
                                                                        prop:value=move || current_rule.get().value
                                                                        on:input=move |ev| {
                                                                            let v = event_target_value(&ev);
                                                                            rows.update(|list| {
                                                                                if let Some(slot) = list.iter_mut().find(|x| x.id == row_id) {
                                                                                    slot.rule.value = v;
                                                                                }
                                                                            });
                                                                        }
                                                                    />
                                                                }.into_any(),
                                                                SmartFieldKind::Text => view! {
                                                                    <input
                                                                        type="text"
                                                                        class="af-v2-input"
                                                                        maxlength="256"
                                                                        aria-label="Rule text value"
                                                                        placeholder="Value…"
                                                                        prop:value=move || current_rule.get().value
                                                                        on:input=move |ev| {
                                                                            let v = event_target_value(&ev);
                                                                            rows.update(|list| {
                                                                                if let Some(slot) = list.iter_mut().find(|x| x.id == row_id) {
                                                                                    slot.rule.value = v;
                                                                                }
                                                                            });
                                                                        }
                                                                    />
                                                                }.into_any(),
                                                            }
                                                        }}
                                                    </div>

                                                    <button
                                                        type="button"
                                                        class="af-v2-icon-btn"
                                                        data-variant="ghost"
                                                        aria-label="Remove rule"
                                                        on:click=move |_| {
                                                            rows.update(|list| list.retain(|x| x.id != row_id));
                                                        }
                                                    >
                                                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                    </button>
                                                </div>
                                            }
                                        }
                                    />

                                    <button
                                        type="button"
                                        class="af-v2-btn mu-smart-add-rule"
                                        disabled=move || { rows.with(Vec::len) >= SMART_MAX_RULES }
                                        on:click=move |_| {
                                            rows.update(|list| {
                                                if list.len() < SMART_MAX_RULES {
                                                    list.push(alloc_row(MusicSmartRule {
                                                        field: MusicSmartField::Genre,
                                                        op: MusicSmartOp::Contains,
                                                        value: String::new(),
                                                    }));
                                                }
                                            });
                                        }
                                    >
                                        <Icon name=IconName::Plus class="af-icon--sm" />
                                        <span>"Add Rule"</span>
                                    </button>
                                </div>

                                <div class="mu-smart-options-grid">
                                    <div class="mu-smart-limit-row">
                                        <label class="mu-checkbox-label">
                                            <input
                                                type="checkbox"
                                                prop:checked=move || limit_enabled.get()
                                                on:change=move |ev| limit_enabled.set(event_target_checked(&ev))
                                            />
                                            <span>"Limit to"</span>
                                        </label>
                                        <input
                                            type="number"
                                            min="1"
                                            max=SMART_MAX_LIMIT.to_string()
                                            class="af-v2-input mu-smart-limit-input"
                                            aria-label="Maximum songs"
                                            disabled=move || !limit_enabled.get()
                                            prop:value=move || limit_val.get()
                                            on:input=move |ev| limit_val.set(event_target_value(&ev))
                                        />
                                        <span class="mu-subtitle">"songs"</span>
                                    </div>

                                    <div class="mu-smart-sort-row">
                                        <label class="af-v2-field">
                                            <span class="mu-field-label"><span>"Selected by"</span></span>
                                            <select
                                                class="af-v2-select"
                                                prop:value=move || sort.get().as_str()
                                                on:change=move |ev| sort.set(MusicSort::parse(&event_target_value(&ev)))
                                            >
                                                {SORT_OPTIONS.into_iter().map(|(s, lbl)| view! {
                                                    <option value=s.as_str()>{lbl}</option>
                                                }).collect_view()}
                                            </select>
                                        </label>

                                        <label class="af-v2-field">
                                            <span class="mu-field-label"><span>"Order"</span></span>
                                            <select
                                                class="af-v2-select"
                                                prop:value=move || dir.get().as_str()
                                                on:change=move |ev| dir.set(SortDir::parse(&event_target_value(&ev)))
                                            >
                                                <option value="desc">"Highest / Newest first"</option>
                                                <option value="asc">"Lowest / A–Z first"</option>
                                            </select>
                                        </label>
                                    </div>

                                    <label class="mu-checkbox-label">
                                        <input
                                            type="checkbox"
                                            prop:checked=move || live.get()
                                            on:change=move |ev| live.set(event_target_checked(&ev))
                                        />
                                        <span>"Keep up to date as your library changes"</span>
                                    </label>

                                    <label class="af-v2-field mu-info-field--full">
                                        <span class="mu-field-label"><span>"Description"</span></span>
                                        <input
                                            type="text"
                                            class="af-v2-input"
                                            maxlength="2000"
                                            placeholder="Optional description"
                                            prop:value=move || description.get()
                                            on:input=move |ev| description.set(event_target_value(&ev))
                                        />
                                    </label>
                                </div>
                            </div>

                            <aside class="mu-smart-preview" aria-label="Live smart playlist preview">
                                <div class="mu-smart-preview-head">
                                    <h3 class="mu-smart-preview-title">"Songs That Fit"</h3>
                                    {move || match preview_data.get() {
                                        Some(Ok(page)) => {
                                            let shown = page.items.len();
                                            let label = if (shown as u64) < page.total {
                                                format!("First {shown} of {}", page.total)
                                            } else {
                                                format!("{} {}", page.total, if page.total == 1 { "song" } else { "songs" })
                                            };
                                            view! { <span class="mu-smart-preview-count">{label}</span> }.into_any()
                                        }
                                        _ if preview_loading.get() => {
                                            view! { <span class="mu-smart-preview-count">"Checking…"</span> }.into_any()
                                        }
                                        _ => ().into_any(),
                                    }}
                                </div>

                                <div class="mu-smart-preview-list">
                                    {move || match preview_data.get() {
                                        None if preview_loading.get() => view! {
                                            <p class="mu-subtitle">"Looking through your library…"</p>
                                        }.into_any(),
                                        None => view! {
                                            <p class="mu-subtitle">"Add a rule to see which songs fit."</p>
                                        }.into_any(),
                                        Some(Err(err)) => view! {
                                            <Callout tone="warn" title="Rule check" body=err />
                                        }.into_any(),
                                        Some(Ok(page)) if page.items.is_empty() => view! {
                                            <p class="mu-subtitle">"No song in your library fits these rules yet."</p>
                                        }.into_any(),
                                        Some(Ok(page)) => view! {
                                            <div class="mu-smart-preview-rows">
                                                {page.items.into_iter().take(40).map(|t| {
                                                    let dur = t.duration_ms.map(format_duration_ms).unwrap_or_default();
                                                    view! {
                                                        <div class="mu-smart-preview-row">
                                                            <MusicArtwork
                                                                art=t.art.clone()
                                                                alt=t.title.clone()
                                                                size=40
                                                                shape=MusicArtworkShape::Square
                                                                thumb=true
                                                            />
                                                            <div class="mu-smart-preview-copy">
                                                                <span class="mu-smart-preview-name">
                                                                    <span class="mu-track-title">{t.title.clone()}</span>
                                                                    {t.explicit.then(|| view! { <ExplicitBadge /> })}
                                                                </span>
                                                                <span class="mu-card-sub">
                                                                    {format!("{} · {} plays", t.artist_display(), t.play_count)}
                                                                </span>
                                                            </div>
                                                            <span class="mu-track-duration">{dur}</span>
                                                        </div>
                                                    }
                                                }).collect_view()}
                                            </div>
                                        }.into_any(),
                                    }}
                                </div>
                            </aside>
                        </div>

                        <div class="mh-dialog-foot">
                            <span class="mu-smart-foot-count" aria-hidden="true">
                                {move || match preview_data.get() {
                                    Some(Ok(page)) => match page.total {
                                        1 => "1 song fits".to_string(),
                                        n => format!("{n} songs fit"),
                                    },
                                    _ => String::new(),
                                }}
                            </span>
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
                                {move || if saving.get() { "Saving…" } else { "Save Smart Playlist" }}
                            </button>
                        </div>
                    </form>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerce_rule_for_field_keeps_every_field_op_pair_valid() {
        for field in ALL_SMART_FIELDS {
            let mut rule = MusicSmartRule {
                field: MusicSmartField::Title,
                op: MusicSmartOp::Contains,
                value: "abc".to_string(),
            };
            coerce_rule_for_field(&mut rule, field);
            assert_eq!(rule.field, field);
            assert!(
                valid_ops_for_field(field).contains(&rule.op),
                "op {:?} should be valid for field {:?}",
                rule.op,
                field
            );
        }
    }

    #[test]
    fn duration_seconds_roundtrip_matches_ms_contract() {
        assert_eq!(duration_secs_to_ms_str("215"), "215000");
        assert_eq!(duration_ms_str_to_secs("215000"), "215");
        assert_eq!(duration_secs_to_ms_str("999999"), "86400000");
    }

    #[test]
    fn presets_produce_non_empty_valid_rules() {
        for key in ["top_rated", "recent_30d", "unplayed", "heavy_rotation"] {
            let (name, rules) = smart_preset_rules(key);
            assert!(!name.is_empty());
            assert!(!rules.rules.is_empty());
            for r in &rules.rules {
                assert!(valid_ops_for_field(r.field).contains(&r.op));
            }
        }
    }
}
