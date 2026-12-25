//! Public YouTube / YouTube Music playlist importer (with live background job progress)
//! and full JSON Library export modal.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    MusicLibraryExportPayload, MusicPlaylistFolder, MusicPlaylistImportJob,
    MusicPlaylistImportRequest, MusicPlaylistImportStatus,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_get, api_post, encode_uri_component, fmt_relative_time};
use crate::components::Callout;
use crate::dialog::trap_tab_in_element;
use crate::icons::{Icon, IconName};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImportExportTab {
    #[default]
    Import,
    Export,
}

/// Validates obvious client-side input problems (empty input or private system YouTube lists)
/// before hitting the server.
pub fn validate_import_input(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Paste a public YouTube or YouTube Music playlist URL or ID.");
    }
    let upper = trimmed.to_ascii_uppercase();
    if matches!(upper.as_str(), "WL" | "LL" | "LM" | "SE")
        || upper.contains("LIST=WL")
        || upper.contains("LIST=LL")
        || upper.contains("LIST=LM")
        || upper.contains("LIST=SE")
    {
        return Err(
            "Private YouTube lists (Watch Later / Liked Music) cannot be imported. Use a public playlist link.",
        );
    }
    Ok(trimmed.to_string())
}

/// Computes integer percentage `0..=100` for an import job's progress bar.
pub fn import_progress_pct(job: &MusicPlaylistImportJob) -> u32 {
    match job.status {
        MusicPlaylistImportStatus::Completed => 100,
        MusicPlaylistImportStatus::Failed => {
            if let Some(tot) = job.total_tracks.filter(|&t| t > 0) {
                ((u64::from(job.imported_tracks) * 100) / u64::from(tot)).min(100) as u32
            } else {
                0
            }
        }
        MusicPlaylistImportStatus::Queued => 8,
        MusicPlaylistImportStatus::Running => match job.total_tracks {
            Some(tot) if tot > 0 => {
                ((u64::from(job.imported_tracks) * 100) / u64::from(tot)).clamp(12, 98) as u32
            }
            _ => (15 + job.pages_fetched.saturating_mul(10)).min(92),
        },
    }
}

fn job_is_active(job: &MusicPlaylistImportJob) -> bool {
    matches!(
        job.status,
        MusicPlaylistImportStatus::Queued | MusicPlaylistImportStatus::Running
    )
}

fn status_badge(status: MusicPlaylistImportStatus) -> (&'static str, &'static str) {
    match status {
        MusicPlaylistImportStatus::Queued => ("neutral", "Queued"),
        MusicPlaylistImportStatus::Running => ("accent", "Importing…"),
        MusicPlaylistImportStatus::Completed => ("ok", "Completed"),
        MusicPlaylistImportStatus::Failed => ("bad", "Failed"),
    }
}

#[component]
pub fn ImportExportModal(
    open: RwSignal<bool>,
    #[prop(optional)] initial_tab: Signal<ImportExportTab>,
    folders: Signal<Vec<MusicPlaylistFolder>>,
    on_imported: Callback<()>,
) -> impl IntoView {
    let app = crate::app();
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let backdrop_pressed = StoredValue::new(false);

    let tab = RwSignal::new(ImportExportTab::Import);
    let url_input = RwSignal::new(String::new());
    let custom_title = RwSignal::new(String::new());
    let folder_id = RwSignal::new(String::new());
    let submitting = RwSignal::new(false);
    let import_err = RwSignal::new(None::<String>);
    let jobs = RwSignal::new(Vec::<MusicPlaylistImportJob>::new());
    let loading_jobs = RwSignal::new(false);
    let poll_gen = StoredValue::new(0u64);

    // Export state
    let export_loading = RwSignal::new(false);
    let export_err = RwSignal::new(None::<String>);
    let export_payload = RwSignal::new(None::<MusicLibraryExportPayload>);
    let copied = RwSignal::new(false);

    let start_poll_loop = move || {
        let gen_id = poll_gen
            .try_update_value(|g| {
                *g = g.wrapping_add(1);
                *g
            })
            .unwrap_or(1);
        spawn_local(async move {
            loop {
                TimeoutFuture::new(900).await;
                if !open.try_get_untracked().unwrap_or(false)
                    || poll_gen.try_get_value() != Some(gen_id)
                {
                    break;
                }
                let active_ids: Vec<String> = jobs
                    .try_with_untracked(|list| {
                        list.iter()
                            .filter(|j| job_is_active(j))
                            .map(|j| j.job_id.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                if active_ids.is_empty() {
                    break;
                }
                let mut any_finished = false;
                for jid in active_ids {
                    let url = format!(
                        "/api/hub/music/playlists/import/{}",
                        encode_uri_component(&jid)
                    );
                    if let Ok(updated) = api_get::<MusicPlaylistImportJob>(&url).await {
                        if !job_is_active(&updated) {
                            any_finished = true;
                        }
                        let _ = jobs.try_update(|list| {
                            if let Some(slot) = list.iter_mut().find(|x| x.job_id == updated.job_id)
                            {
                                *slot = updated;
                            } else {
                                list.insert(0, updated);
                            }
                        });
                    }
                }
                if any_finished {
                    let _ = on_imported.try_run(());
                }
            }
        });
    };

    Effect::new(move |_| {
        if !open.get() {
            let _ = poll_gen.try_update_value(|g| *g = g.wrapping_add(1));
            return;
        }
        tab.set(initial_tab.get_untracked());
        import_err.set(None);
        export_err.set(None);
        copied.set(false);
        loading_jobs.set(true);
        spawn_local(async move {
            if let Ok(list) =
                api_get::<Vec<MusicPlaylistImportJob>>("/api/hub/music/playlists/imports").await
            {
                let has_active = list.iter().any(job_is_active);
                let _ = jobs.try_set(list);
                if has_active {
                    start_poll_loop();
                }
            }
            let _ = loading_jobs.try_set(false);
        });
    });

    let close = move || {
        open.set(false);
    };

    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            open.set(false);
        }
    });
    on_cleanup(move || esc_handle.remove());

    let submit_import = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if submitting.get_untracked() {
            return;
        }
        let validated = match validate_import_input(&url_input.get_untracked()) {
            Ok(v) => v,
            Err(msg) => {
                import_err.set(Some(msg.to_string()));
                return;
            }
        };
        let title_opt = {
            let t = custom_title.get_untracked().trim().to_string();
            (!t.is_empty()).then_some(t)
        };
        let folder_opt = {
            let f = folder_id.get_untracked().trim().to_string();
            (!f.is_empty()).then_some(f)
        };
        submitting.set(true);
        import_err.set(None);
        spawn_local(async move {
            match api_post::<MusicPlaylistImportRequest, MusicPlaylistImportJob>(
                "/api/hub/music/playlists/import",
                &MusicPlaylistImportRequest {
                    url_or_id: validated,
                    title: title_opt,
                    folder_id: folder_opt,
                },
            )
            .await
            {
                Ok(job) => {
                    let _ = submitting.try_set(false);
                    let _ = url_input.try_set(String::new());
                    let _ = custom_title.try_set(String::new());
                    let _ = jobs.try_update(|list| {
                        list.retain(|x| x.job_id != job.job_id);
                        list.insert(0, job);
                    });
                    app.show_toast("ok", "Playlist import started.");
                    let _ = on_imported.try_run(());
                    start_poll_loop();
                }
                Err(e) => {
                    let _ = submitting.try_set(false);
                    let _ = import_err.try_set(Some(e.message));
                }
            }
        });
    };

    let load_export_preview = move |_| {
        if export_loading.get_untracked() {
            return;
        }
        export_loading.set(true);
        export_err.set(None);
        spawn_local(async move {
            match api_get::<MusicLibraryExportPayload>("/api/hub/music/library/export").await {
                Ok(payload) => {
                    let _ = export_payload.try_set(Some(payload));
                }
                Err(e) => {
                    let _ = export_err.try_set(Some(e.message));
                }
            }
            let _ = export_loading.try_set(false);
        });
    };

    let copy_export_json = move |_| {
        let Some(payload) = export_payload.get_untracked() else {
            return;
        };
        let Ok(json) = serde_json::to_string_pretty(&payload) else {
            return;
        };
        if let Some(window) = web_sys::window() {
            let clip = window.navigator().clipboard();
            let promise = clip.write_text(&json);
            spawn_local(async move {
                if wasm_bindgen_futures::JsFuture::from(promise).await.is_ok() {
                    let _ = copied.try_set(true);
                    app.show_toast("ok", "Copied library export JSON to clipboard.");
                } else {
                    app.show_toast("bad", "Clipboard access was denied.");
                }
            });
        }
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
                    class="mh-modal mu-dlg mu-imp-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-imp-title"
                    on:keydown=move |ev| {
                        if let Some(el) = dialog_ref.get_untracked() {
                            trap_tab_in_element(&ev, el.as_ref());
                        }
                    }
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="mu-imp-title" class="mh-dialog-title">
                                "Import & Export"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Bring in a public YouTube Music playlist, or save a copy of your library."
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Import and Export"
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </div>

                    <div class="mh-dialog-body">
                        <div class="af-v2-seg" role="tablist" aria-label="Import or Export">
                            <button
                                type="button"
                                class=move || {
                                    if tab.get() == ImportExportTab::Import {
                                        "af-v2-seg-btn af-v2-seg-btn--active"
                                    } else {
                                        "af-v2-seg-btn"
                                    }
                                }
                                role="tab"
                                aria-selected=move || (tab.get() == ImportExportTab::Import).to_string()
                                aria-pressed=move || (tab.get() == ImportExportTab::Import).to_string()
                                on:click=move |_| tab.set(ImportExportTab::Import)
                            >
                                "Import from Link"
                            </button>
                            <button
                                type="button"
                                class=move || {
                                    if tab.get() == ImportExportTab::Export {
                                        "af-v2-seg-btn af-v2-seg-btn--active"
                                    } else {
                                        "af-v2-seg-btn"
                                    }
                                }
                                role="tab"
                                aria-selected=move || (tab.get() == ImportExportTab::Export).to_string()
                                aria-pressed=move || (tab.get() == ImportExportTab::Export).to_string()
                                on:click=move |_| tab.set(ImportExportTab::Export)
                            >
                                "Export Library"
                            </button>
                        </div>

                        {move || match tab.get() {
                            ImportExportTab::Import => view! {
                                <div class="mu-imp-section">
                                    {move || import_err.get().map(|err| view! {
                                        <Callout tone="bad" title="Import error" body=err />
                                    })}

                                    <form class="mu-imp-form" on:submit=submit_import>
                                        <label class="af-v2-field">
                                            <span class="mu-field-label">
                                                <span>"Link to a public YouTube Music playlist"</span>
                                            </span>
                                            <input
                                                type="text"
                                                class="af-v2-input"
                                                placeholder="https://music.youtube.com/playlist?list=PL..."
                                                prop:value=move || url_input.get()
                                                on:input=move |ev| url_input.set(event_target_value(&ev))
                                            />
                                            <span class="mu-field-hint">
                                                "Up to 1,000 songs, imported in the background. Private playlists cannot be imported."
                                            </span>
                                        </label>

                                        <div class="mu-imp-row">
                                            <label class="af-v2-field">
                                                <span class="mu-field-label"><span>"Custom name (optional)"</span></span>
                                                <input
                                                    type="text"
                                                    class="af-v2-input"
                                                    maxlength="200"
                                                    placeholder="Use playlist's original title"
                                                    prop:value=move || custom_title.get()
                                                    on:input=move |ev| custom_title.set(event_target_value(&ev))
                                                />
                                            </label>

                                            <label class="af-v2-field">
                                                <span class="mu-field-label"><span>"Save to folder"</span></span>
                                                <select
                                                    class="af-v2-select"
                                                    prop:value=move || folder_id.get()
                                                    on:change=move |ev| folder_id.set(event_target_value(&ev))
                                                >
                                                    <option value="">"None (Top level)"</option>
                                                    {move || folders.get().into_iter().map(|f| view! {
                                                        <option value=f.id>{f.title}</option>
                                                    }).collect_view()}
                                                </select>
                                            </label>
                                        </div>

                                        <div class="mu-imp-submit-row">
                                            <button
                                                type="submit"
                                                class="af-v2-btn-primary"
                                                disabled=move || submitting.get()
                                            >
                                                <Icon name=IconName::Upload class="af-icon--sm" />
                                                <span>
                                                    {move || if submitting.get() { "Starting Import…" } else { "Import Playlist" }}
                                                </span>
                                            </button>
                                        </div>
                                    </form>

                                    <div class="mu-imp-jobs">
                                        <h3 class="mu-imp-jobs-title">"Recent Imports"</h3>
                                        {move || {
                                            if loading_jobs.get() && jobs.with(Vec::is_empty) {
                                                return view! { <p class="mu-subtitle">"Loading your imports…"</p> }.into_any();
                                            }
                                            let list = jobs.get();
                                            if list.is_empty() {
                                                return view! {
                                                    <p class="mu-subtitle">"Nothing imported yet."</p>
                                                }.into_any();
                                            }
                                            view! {
                                                <div class="mu-imp-job-list">
                                                    {list.into_iter().map(|job| {
                                                        let (tone, badge_label) = status_badge(job.status);
                                                        let pct = import_progress_pct(&job);
                                                        let count_copy = match job.total_tracks {
                                                            Some(tot) => format!("{} / {tot} songs imported", job.imported_tracks),
                                                            None => format!("{} songs imported", job.imported_tracks),
                                                        };
                                                        let skipped_copy = if job.skipped_tracks > 0 {
                                                            format!(" · {} skipped", job.skipped_tracks)
                                                        } else {
                                                            String::new()
                                                        };
                                                        let open_pid = job.playlist_id.clone();
                                                        let updated = fmt_relative_time(&job.updated_at);
                                                        view! {
                                                            <div class="mu-imp-job-card">
                                                                <div class="mu-imp-job-head">
                                                                    <div class="mu-imp-job-meta">
                                                                        <span class="mu-card-title">{job.title.clone()}</span>
                                                                        <span class="mu-card-meta">
                                                                            {format!("{count_copy}{skipped_copy} · {updated}")}
                                                                        </span>
                                                                    </div>
                                                                    <span class="mu-imp-job-state" data-tone=tone>{badge_label}</span>
                                                                </div>
                                                                <div
                                                                    class="mu-imp-progress-track"
                                                                    role="progressbar"
                                                                    aria-valuenow=pct.to_string()
                                                                    aria-valuemin="0"
                                                                    aria-valuemax="100"
                                                                >
                                                                    <span
                                                                        class="mu-imp-progress-fill"
                                                                        data-tone=tone
                                                                        style:width=format!("{pct}%")
                                                                    ></span>
                                                                </div>
                                                                {job.error.map(|e| view! {
                                                                    <p class="mu-imp-job-err">{e}</p>
                                                                })}
                                                                {open_pid.map(|pid| {
                                                                    let href = format!("/music/playlist/{}", encode_uri_component(&pid));
                                                                    view! {
                                                                        <div class="mu-imp-job-actions">
                                                                            <button
                                                                                type="button"
                                                                                class="af-v2-btn"
                                                                                on:click=move |_| {
                                                                                    open.set(false);
                                                                                    app.navigate(&href);
                                                                                }
                                                                            >
                                                                                "Open Playlist"
                                                                            </button>
                                                                        </div>
                                                                    }
                                                                })}
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            }.into_any()
                                        }}
                                    </div>
                                </div>
                            }.into_any(),
                            ImportExportTab::Export => view! {
                                <div class="mu-imp-section">
                                    <p class="mu-subtitle">
                                        "One file (JSON) with your songs, albums, artists, playlists, folders, pins and Music settings."
                                    </p>

                                    {move || export_err.get().map(|err| view! {
                                        <Callout tone="bad" title="Export failed" body=err />
                                    })}

                                    <div class="mu-pill-bar">
                                        <a
                                            class="af-v2-btn-primary"
                                            href="/api/hub/music/library/export"
                                            download="mchub-music-library.json"
                                        >
                                            <Icon name=IconName::Download class="af-icon--sm" />
                                            <span>"Download Library"</span>
                                        </a>
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            disabled=move || export_loading.get()
                                            on:click=load_export_preview
                                        >
                                                                                        <span>
                                                {move || if export_loading.get() { "Counting…" } else { "Show What Is In It" }}
                                            </span>
                                        </button>
                                    </div>

                                    {move || export_payload.get().map(|p| {
                                        let exported = fmt_relative_time(&p.exported_at);
                                        view! {
                                            <div class="mu-imp-export-summary">
                                                <div class="mu-kpi-row">
                                                    <div class="mu-kpi-card">
                                                        <span class="mu-kpi-label">"Songs"</span>
                                                        <span class="mu-kpi-value">{p.songs.len().to_string()}</span>
                                                    </div>
                                                    <div class="mu-kpi-card">
                                                        <span class="mu-kpi-label">"Albums"</span>
                                                        <span class="mu-kpi-value">{p.albums.len().to_string()}</span>
                                                    </div>
                                                    <div class="mu-kpi-card">
                                                        <span class="mu-kpi-label">"Artists"</span>
                                                        <span class="mu-kpi-value">{p.artists.len().to_string()}</span>
                                                    </div>
                                                    <div class="mu-kpi-card">
                                                        <span class="mu-kpi-label">"Playlists"</span>
                                                        <span class="mu-kpi-value">{p.playlists.len().to_string()}</span>
                                                    </div>
                                                    <div class="mu-kpi-card">
                                                        <span class="mu-kpi-label">"Folders"</span>
                                                        <span class="mu-kpi-value">{p.folders.len().to_string()}</span>
                                                    </div>
                                                    <div class="mu-kpi-card">
                                                        <span class="mu-kpi-label">"Pins"</span>
                                                        <span class="mu-kpi-value">{p.pins.len().to_string()}</span>
                                                    </div>
                                                </div>
                                                <div class="mu-imp-export-foot">
                                                    <span class="mu-card-meta">
                                                        {format!("Schema v{} · generated {exported}", p.schema_version)}
                                                    </span>
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=copy_export_json
                                                    >
                                                        {move || if copied.get() {
                                                            view! { <Icon name=IconName::Check class="af-icon--sm" /> }.into_any()
                                                        } else {
                                                            view! { <Icon name=IconName::Copy class="af-icon--sm" /> }.into_any()
                                                        }}
                                                        <span>{move || if copied.get() { "Copied" } else { "Copy JSON" }}</span>
                                                    </button>
                                                </div>
                                            </div>
                                        }
                                    })}
                                </div>
                            }.into_any(),
                        }}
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_import_input_blocks_empty_and_private_lists() {
        assert!(validate_import_input("   ").is_err());
        assert!(validate_import_input("WL").is_err());
        assert!(validate_import_input("https://music.youtube.com/playlist?list=LL").is_err());
        assert!(validate_import_input("https://youtube.com/playlist?list=LM").is_err());
        assert!(
            validate_import_input("https://music.youtube.com/playlist?list=PLDemo1234").is_ok()
        );
    }

    #[test]
    fn import_progress_pct_stays_bounded() {
        let mut job = MusicPlaylistImportJob {
            status: MusicPlaylistImportStatus::Queued,
            ..Default::default()
        };
        assert_eq!(import_progress_pct(&job), 8);

        job.status = MusicPlaylistImportStatus::Running;
        job.imported_tracks = 25;
        job.total_tracks = Some(50);
        assert_eq!(import_progress_pct(&job), 50);

        job.status = MusicPlaylistImportStatus::Completed;
        assert_eq!(import_progress_pct(&job), 100);
    }
}
