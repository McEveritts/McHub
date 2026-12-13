//! Admin Operations → Backups off-site S3 management panel (Phase 2).

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{S3BackupObject, S3BackupsListResponse, S3ProbeResponse, S3PruneResponse};
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_post_empty, encode_uri_component, fmt_date_time, focus_by_id, get_json_cancellable,
    RequestCanceler,
};
use crate::components::{Callout, Chip};
use crate::icons::{Icon, IconName};

const S3_PRUNE_BTN_ID: &str = "mh-s3-prune-btn";
const S3_PRUNE_CONFIRM_ID: &str = "mh-s3-prune-confirm";

fn plural_word(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn format_backup_size(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

fn render_s3_backup_row(obj: S3BackupObject, pre_migration: bool) -> impl IntoView {
    let size_label = format_backup_size(obj.bytes);
    let download_href = format!(
        "/api/hub/admin/s3-backups/{}/download",
        encode_uri_component(&obj.filename)
    );
    let download_name = obj.filename.clone();
    let download_aria = if pre_migration {
        format!("Download off-site pre-migration snapshot {}", obj.filename)
    } else {
        format!("Download off-site backup {}", obj.filename)
    };
    let meta = format!("{size_label} · {}", fmt_date_time(&obj.last_modified));
    view! {
        <div class="mh-ops-list-row mh-ops-backup-row">
            <div class="mh-ops-backup-meta">
                <code class="mh-ops-filename">{obj.filename}</code>
                <span class="mh-muted">{meta}</span>
            </div>
            <a
                class="af-v2-btn af-v2-btn--sm mh-ops-backup-dl"
                href=download_href
                download=download_name
                aria-label=download_aria
            >
                <Icon name=IconName::Download class="af-icon--sm" />
                <span>"Download"</span>
            </a>
        </div>
    }
}

#[component]
pub fn AdminS3BackupsPanel() -> impl IntoView {
    let ctx = crate::app();

    let s3_data = RwSignal::new(None::<S3BackupsListResponse>);
    let loading = RwSignal::new(false);
    let load_error = RwSignal::new(None::<String>);
    let testing = RwSignal::new(false);
    let probe_result = RwSignal::new(None::<S3ProbeResponse>);
    let pruning = RwSignal::new(false);
    let confirm_prune = RwSignal::new(false);
    let prune_result = RwSignal::new(None::<S3PruneResponse>);
    let action_error = RwSignal::new(None::<String>);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = canceler.try_with_value(RequestCanceler::abort);
    });

    let load_list = move || {
        let Some(req_canceler) = canceler.try_get_value() else {
            return;
        };
        let _ = loading.try_set(true);
        let _ = load_error.try_set(None);
        spawn_local(async move {
            let Some(res) = get_json_cancellable::<S3BackupsListResponse>(
                "/api/hub/admin/s3-backups",
                &req_canceler,
            )
            .await
            else {
                return;
            };
            let _ = loading.try_set(false);
            match res {
                Ok(data) => {
                    let _ = s3_data.try_set(Some(data));
                }
                Err(err) => {
                    let _ = load_error.try_set(Some(err.message));
                }
            }
        });
    };

    load_list();

    let run_probe = move |_| {
        if testing.get_untracked() || pruning.get_untracked() {
            return;
        }
        testing.set(true);
        action_error.set(None);
        probe_result.set(None);
        confirm_prune.set(false);
        spawn_local(async move {
            let res = api_post_empty::<S3ProbeResponse>("/api/hub/admin/s3-backups/test").await;
            let _ = testing.try_set(false);
            match res {
                Ok(report) => {
                    let _ = probe_result.try_set(Some(report));
                }
                Err(err) => {
                    let _ = action_error.try_set(Some(err.message));
                }
            }
        });
    };

    let run_prune = move |_| {
        if pruning.get_untracked() || testing.get_untracked() {
            return;
        }
        pruning.set(true);
        confirm_prune.set(false);
        action_error.set(None);
        prune_result.set(None);
        spawn_local(async move {
            TimeoutFuture::new(0).await;
            focus_by_id(S3_PRUNE_BTN_ID);
        });
        spawn_local(async move {
            let res = api_post_empty::<S3PruneResponse>("/api/hub/admin/s3-backups/prune").await;
            let _ = pruning.try_set(false);
            match res {
                Ok(report) => {
                    if report.ok {
                        let toast_msg = if report.deleted.is_empty() {
                            format!(
                                "Off-site backups already within limit ({} kept).",
                                report.kept_count
                            )
                        } else {
                            format!(
                                "Pruned {} old off-site {}; kept {}.",
                                report.deleted.len(),
                                if report.deleted.len() == 1 {
                                    "backup"
                                } else {
                                    "backups"
                                },
                                report.kept_count
                            )
                        };
                        ctx.show_toast("ok", toast_msg);
                    }
                    let _ = prune_result.try_set(Some(report));
                    load_list();
                }
                Err(err) => {
                    let _ = action_error.try_set(Some(err.message));
                }
            }
        });
    };

    let is_configured =
        Memo::new(move |_| s3_data.with(|d| d.as_ref().is_some_and(|s| s.configured)));

    view! {
        <section class="mh-ops-card" aria-labelledby="mh-s3-backups-title">
            <div class="mh-ops-bar">
                <div class="mh-s3-title-row">
                    <h3 id="mh-s3-backups-title" class="mh-ops-card-title">"Off-site S3 backups"</h3>
                    {move || s3_data.get().map(|d| {
                        if d.configured {
                            view! { <Chip tone="ok" xs=true>"Configured"</Chip> }.into_any()
                        } else {
                            view! { <Chip tone="neutral" xs=true>"Not configured"</Chip> }.into_any()
                        }
                    })}
                </div>

                <Show when=move || is_configured.get()>
                    <div class="mh-s3-actions">
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            aria-label="Refresh off-site S3 backups"
                            title="Refresh off-site list"
                            aria-disabled=move || {
                                (loading.get() || testing.get() || pruning.get()).to_string()
                            }
                            on:click=move |_| {
                                if !loading.get_untracked()
                                    && !testing.get_untracked()
                                    && !pruning.get_untracked()
                                {
                                    load_list();
                                }
                            }
                        >
                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                            <span>"Refresh"</span>
                        </button>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            aria-disabled=move || (testing.get() || pruning.get()).to_string()
                            on:click=run_probe
                        >
                            <Icon name=IconName::ShieldCheck class="af-icon--sm" />
                            <span>{move || if testing.get() { "Testing…" } else { "Test S3 connection" }}</span>
                        </button>
                        <button
                            id=S3_PRUNE_BTN_ID
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            aria-expanded=move || confirm_prune.get().to_string()
                            aria-controls=move || confirm_prune.get().then_some(S3_PRUNE_CONFIRM_ID)
                            aria-disabled=move || (pruning.get() || testing.get()).to_string()
                            on:click=move |_| {
                                if pruning.get_untracked() || testing.get_untracked() {
                                    return;
                                }
                                action_error.set(None);
                                confirm_prune.update(|v| *v = !*v);
                            }
                        >
                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                            <span>{move || if pruning.get() { "Pruning…" } else { "Prune old backups" }}</span>
                        </button>
                    </div>
                </Show>
            </div>

            {move || load_error.get().map(|err| view! {
                <Callout tone="bad" title="Could not load off-site S3 backups" body=err>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        disabled=move || loading.get()
                        on:click=move |_| load_list()
                    >
                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        <span>"Retry"</span>
                    </button>
                </Callout>
            })}

            {move || {
                let Some(resp) = s3_data.get() else {
                    return loading.get().then(|| view! {
                        <div class="mh-ops-list" role="status" aria-busy="true">
                            <span class="af-sr-only">"Loading off-site S3 backups…"</span>
                            <div class="af-v2-skeleton mh-skeleton--row" aria-hidden="true" />
                            <div class="af-v2-skeleton mh-skeleton--row" aria-hidden="true" />
                        </div>
                    }).into_any();
                };

                if !resp.configured {
                    return view! {
                        <>
                            <p class="af-v2-hint">
                                "Off-site S3 backups are not configured. Set the S3 environment variables on your McHub host to automatically upload SQLite snapshots to AWS S3, MinIO, Cloudflare R2, or Backblaze B2."
                            </p>
                            <details class="mh-ops-details">
                                <summary class="mh-ops-details-summary">"Required S3 environment variables"</summary>
                                <code class="mh-ops-path mh-s3-env-list">
                                    {"MCHUB_BACKUP_S3_ENDPOINT=https://s3.example.com\nMCHUB_BACKUP_S3_BUCKET=my-mchub-backups\nMCHUB_BACKUP_S3_REGION=us-east-1\nMCHUB_BACKUP_S3_PREFIX=mchub-backups/\nMCHUB_BACKUP_S3_ACCESS_KEY_ID=...\nMCHUB_BACKUP_S3_SECRET_ACCESS_KEY=...\nMCHUB_BACKUP_S3_PATH_STYLE=true\nMCHUB_BACKUP_S3_RETAIN_COUNT=14"}
                                </code>
                            </details>
                        </>
                    }
                    .into_any();
                }

                let bucket = resp.bucket.clone().unwrap_or_else(|| "—".to_string());
                let bucket_title = bucket.clone();
                let region = resp.region.clone().unwrap_or_else(|| "—".to_string());
                let prefix_display = match resp.prefix.as_deref() {
                    Some(p) if !p.is_empty() => p.to_string(),
                    _ => "Bucket root (/)".to_string(),
                };
                let prefix_title = prefix_display.clone();
                let retain_count = resp.retain_count;
                let regular_count = resp.backups.len();
                let excess_count = regular_count.saturating_sub(retain_count);
                let is_truncated = resp.truncated.unwrap_or(false);
                let backups = resp.backups.clone();
                let pre_backups = resp.pre_migration_backups.clone();

                view! {
                    <>
                        <dl class="af-v2-facts mh-ops-facts">
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Bucket"</dt>
                                <dd class="af-v2-fact-value" title=bucket_title>{bucket}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Region"</dt>
                                <dd class="af-v2-fact-value">{region}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Prefix"</dt>
                                <dd class="af-v2-fact-value" title=prefix_title>{prefix_display}</dd>
                            </div>
                            <div class="af-v2-fact">
                                <dt class="af-v2-fact-label">"Retention"</dt>
                                <dd class="af-v2-fact-value">{format!("Keep newest {retain_count}")}</dd>
                            </div>
                        </dl>

                        {move || confirm_prune.get().then(|| {
                            let prompt = if excess_count > 0 {
                                format!(
                                    "Permanently delete {} and keep the newest {retain_count}? Pre-migration snapshots are never deleted.",
                                    plural_word(excess_count, "older off-site backup", "older off-site backups")
                                )
                            } else {
                                format!(
                                    "Currently within the {retain_count}-backup retention limit ({} stored). Confirm to re-check off-site storage and prune any older backups. Pre-migration snapshots are never deleted.",
                                    plural_word(regular_count, "backup", "backups")
                                )
                            };
                            view! {
                                <div
                                    id=S3_PRUNE_CONFIRM_ID
                                    class="mh-s3-confirm"
                                    role="region"
                                    aria-label="Confirm off-site backup prune"
                                >
                                    <p class="mh-s3-confirm-copy">{prompt}</p>
                                    <div class="mh-s3-confirm-actions">
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            disabled=move || pruning.get()
                                            on:click=move |_| {
                                                confirm_prune.set(false);
                                                spawn_local(async move {
                                                    TimeoutFuture::new(0).await;
                                                    focus_by_id(S3_PRUNE_BTN_ID);
                                                });
                                            }
                                        >
                                            "Cancel"
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-tone="bad"
                                            disabled=move || pruning.get()
                                            on:click=run_prune
                                        >
                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                            <span>"Confirm prune"</span>
                                        </button>
                                    </div>
                                </div>
                            }
                        })}

                        {move || action_error.get().map(|err| view! {
                            <Callout tone="bad" title="S3 operation failed" body=err />
                        })}

                        {move || probe_result.get().map(|res| {
                            if res.ok {
                                view! {
                                    <Callout
                                        tone="ok"
                                        title=format!("S3 connection passed ({} ms)", res.latency_ms)
                                        body=res.message
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <Callout
                                        tone="bad"
                                        title=format!("S3 connection failed ({} ms)", res.latency_ms)
                                        body=res.message
                                    />
                                }.into_any()
                            }
                        })}

                        {move || prune_result.get().map(|res| {
                            if !res.ok {
                                view! {
                                    <Callout
                                        tone="warn"
                                        title="Off-site prune completed with errors"
                                        body=format!(
                                            "Removed {}, kept {}, and failed to delete {}.",
                                            plural_word(res.deleted.len(), "backup", "backups"),
                                            res.kept_count,
                                            res.failed_count
                                        )
                                    />
                                }.into_any()
                            } else if res.deleted.is_empty() {
                                view! {
                                    <Callout
                                        tone="ok"
                                        title="Off-site backups already within retention limit"
                                        body=format!(
                                            "Kept {} (limit {}). No off-site files were deleted.",
                                            plural_word(res.kept_count, "off-site backup", "off-site backups"),
                                            res.retain_count
                                        )
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <Callout
                                        tone="ok"
                                        title=format!(
                                            "Pruned {}",
                                            plural_word(res.deleted.len(), "old off-site backup", "old off-site backups")
                                        )
                                        body=format!(
                                            "Kept the newest {} (limit {}). Pre-migration snapshots were untouched.",
                                            plural_word(res.kept_count, "backup", "backups"),
                                            res.retain_count
                                        )
                                    />
                                }.into_any()
                            }
                        })}

                        {is_truncated.then(|| view! {
                            <Callout
                                tone="warn"
                                title="Off-site listing truncated"
                                body="More objects exist under this prefix than can be listed in one pass. Automatic pruning is paused until fewer objects remain under the prefix."
                            />
                        })}

                        {if backups.is_empty() {
                            view! {
                                <p class="af-v2-hint">
                                    "No off-site backups found under this prefix yet. Use Run backup now to upload a snapshot."
                                </p>
                            }.into_any()
                        } else {
                            view! {
                                <>
                                    <h4 class="mh-s3-section-head">
                                        {format!("Off-site backups ({regular_count})")}
                                    </h4>
                                    <div class="mh-ops-list">
                                        {backups
                                            .into_iter()
                                            .map(|obj| render_s3_backup_row(obj, false))
                                            .collect_view()}
                                    </div>
                                </>
                            }.into_any()
                        }}

                        {(!pre_backups.is_empty()).then(|| {
                            let pre_count = pre_backups.len();
                            view! {
                                <details class="mh-ops-details">
                                    <summary class="mh-ops-details-summary">
                                        {format!("Off-site pre-migration snapshots ({pre_count})")}
                                    </summary>
                                    <p class="af-v2-hint">
                                        "Protected snapshots captured before schema migrations. Retention pruning never deletes these files."
                                    </p>
                                    <div class="mh-ops-list">
                                        {pre_backups
                                            .into_iter()
                                            .map(|obj| render_s3_backup_row(obj, true))
                                            .collect_view()}
                                    </div>
                                </details>
                            }
                        })}
                    </>
                }
                .into_any()
            }}
        </section>
    }
}
