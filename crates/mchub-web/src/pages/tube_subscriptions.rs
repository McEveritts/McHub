//! Dedicated YouTube Subscriptions Manager (`/youtube/subscriptions`, `/feed/channels`).
//!
//! Manages 0–2,000 subscribed channels and channel groups with client-side search,
//! filtering, sorting, progressive keyed rendering, bulk operations, single/bulk/delete-all
//! Undo recovery toasts, and live multi-device WebSocket refreshes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gloo_events::EventListener;
use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{
    TubeChannelDetail, TubeChannelGroup, TubeChannelGroupRequest, TubeDeleteAllSubscriptionsResult,
    TubeResolveResponse, TubeSubscriptionBulkAction, TubeSubscriptionBulkRequest,
    TubeSubscriptionBulkResult, TubeSubscriptionItem, TubeSubscriptionRestoreResult,
    TubeSubscriptionSnapshot, TUBE_MAX_GROUP_NAME_CHARS, TUBE_MAX_SUBSCRIPTIONS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_delete, api_get, api_post, api_put, encode_uri_component, fmt_relative_time};
use crate::components::{Callout, EmptyState};
use crate::icons::{Icon, IconName};
use crate::pages::tube_views::{channel_initials, go, verified_badge, ConfirmDialog, GroupDialog};
use crate::tube::player_host::TubeDialog;
use crate::tube::routing::{tube_channel_href, TubeView};
use crate::tube::state::{provide_tube_context, tube_ctx, TubeUiContext};
use crate::tube::subscriptions::{
    build_group_membership_map, chunk_restore_batches, compute_filter_counts,
    filter_and_sort_indices, format_month_year, parse_add_channel_input, ChannelInputTarget,
    IndexedSubscription, SubscriptionFilter, SubscriptionFilterCounts, SubscriptionSort,
    DELETE_ALL_TYPED_CONFIRM_THRESHOLD, RENDER_PAGE_STEP, RESTORE_BATCH_MAX_ITEMS,
};
use crate::AppContext;

const API: &str = "/api/hub/tube";
const SEARCH_DEBOUNCE_MS: u32 = 120;
const WS_REFRESH_DEBOUNCE_MS: u32 = 300;
const UNDO_TOAST_MS: u32 = 10_000;
const DELETE_ALL_UNDO_TOAST_MS: u32 = 15_000;
const SKELETON_ROW_COUNT: usize = 8;

fn tube() -> TubeUiContext {
    tube_ctx().unwrap_or_else(provide_tube_context)
}

#[cfg(target_arch = "wasm32")]
fn now_unix_secs() -> i64 {
    (js_sys::Date::now() / 1000.0) as i64
}

#[cfg(not(target_arch = "wasm32"))]
fn now_unix_secs() -> i64 {
    0
}

fn plural(n: usize, singular: &'static str, plural_form: &'static str) -> &'static str {
    if n == 1 {
        singular
    } else {
        plural_form
    }
}

fn format_thousands(n: usize) -> String {
    let raw = n.to_string();
    let len = raw.len();
    if len <= 3 {
        return raw;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn input_checked(ev: &web_sys::Event) -> bool {
    ev.target()
        .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
        .is_some_and(|el| el.checked())
}

fn any_modal_open() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.query_selector(r#"[aria-modal="true"]"#).ok().flatten())
        .is_some()
}

fn active_element_is_text_field() -> bool {
    let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
    else {
        return false;
    };
    let tag = el.tag_name();
    if tag.eq_ignore_ascii_case("TEXTAREA") || tag.eq_ignore_ascii_case("SELECT") {
        return true;
    }
    if tag.eq_ignore_ascii_case("INPUT") {
        let input_type = el
            .get_attribute("type")
            .unwrap_or_else(|| "text".to_string());
        return !input_type.eq_ignore_ascii_case("checkbox")
            && !input_type.eq_ignore_ascii_case("radio");
    }
    false
}

fn confirm_count_matches(typed: &str, expected: usize) -> bool {
    let normalized: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ',')
        .collect();
    !normalized.is_empty() && normalized == expected.to_string()
}

#[derive(Clone, Debug)]
struct GroupDialogMode {
    editing: Option<TubeChannelGroup>,
    initial_channel_ids: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BulkGroupMode {
    Add,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SnapshotLoadState {
    Loading,
    Error(String),
    Ready,
}

/// Shows an actionable Undo toast that restores `removed` subscriptions in batches via
/// `POST /api/hub/tube/subscriptions/restore`. Safe even if the user navigates away before
/// clicking Undo: `on_restored` is invoked via `try_run`.
fn spawn_undo_restore(
    app: AppContext,
    tube: TubeUiContext,
    message: String,
    removed: Vec<TubeSubscriptionItem>,
    groups_were_deleted: bool,
    duration_ms: u32,
    on_restored: Option<Callback<()>>,
) {
    if removed.is_empty() {
        tube.toast("ok", message);
        return;
    }
    let triggered = Arc::new(AtomicBool::new(false));
    let on_undo = Callback::new(move |()| {
        if triggered.swap(true, Ordering::SeqCst) {
            return;
        }
        app.dismiss_toast_after_action();
        let items = removed.clone();
        spawn_local(async move {
            let batches = chunk_restore_batches(&items, RESTORE_BATCH_MAX_ITEMS);
            let mut total_restored = 0usize;
            let mut first_err: Option<String> = None;
            for batch in batches {
                match api_post::<_, TubeSubscriptionRestoreResult>(
                    &format!("{API}/subscriptions/restore"),
                    &batch,
                )
                .await
                {
                    Ok(res) => {
                        total_restored = total_restored.saturating_add(res.imported);
                    }
                    Err(err) => {
                        first_err = Some(err.message);
                        break;
                    }
                }
            }

            if let Some(err_msg) = first_err {
                if total_restored > 0 {
                    tube.toast(
                        "warn",
                        format!(
                            "Restored {} {}, but stopped early: {err_msg}",
                            format_thousands(total_restored),
                            plural(total_restored, "subscription", "subscriptions")
                        ),
                    );
                    if let Some(cb) = on_restored {
                        let _ = cb.try_run(());
                    }
                } else {
                    tube.toast("bad", format!("Couldn't restore subscriptions: {err_msg}"));
                }
                return;
            }

            if total_restored == 0 {
                tube.toast("ok", "Subscriptions already restored");
            } else if groups_were_deleted {
                tube.toast(
                    "ok",
                    format!(
                        "Restored {} {} (deleted groups were not restored)",
                        format_thousands(total_restored),
                        plural(total_restored, "subscription", "subscriptions")
                    ),
                );
            } else {
                tube.toast(
                    "ok",
                    format!(
                        "Restored {} {}",
                        format_thousands(total_restored),
                        plural(total_restored, "subscription", "subscriptions")
                    ),
                );
            }
            if let Some(cb) = on_restored {
                let _ = cb.try_run(());
            }
        });
    });

    app.show_toast_with_action("ok", message, "Undo", on_undo, duration_ms);
}

#[component]
pub(crate) fn SubscriptionsView() -> impl IntoView {
    let app = crate::app();
    let tube = tube();

    let snapshot = RwSignal::new(None::<Result<TubeSubscriptionSnapshot, String>>);
    let refreshing = RwSignal::new(false);
    let mutating = RwSignal::new(false);
    let pending_ids = RwSignal::new(HashSet::<String>::new());
    let seq = StoredValue::new(0u64);

    let search_input = RwSignal::new(String::new());
    let query = RwSignal::new(String::new());
    let search_timer = StoredValue::new_local(None::<Timeout>);
    let ws_timer = StoredValue::new_local(None::<Timeout>);

    let filter = RwSignal::new(SubscriptionFilter::All);
    let sort = RwSignal::new(SubscriptionSort::NameAsc);
    let render_limit = RwSignal::new(RENDER_PAGE_STEP);
    let selected = RwSignal::new(HashSet::<String>::new());

    let add_dialog_open = RwSignal::new(false);
    let group_dialog = RwSignal::new(None::<GroupDialogMode>);
    let deleting_group = RwSignal::new(None::<TubeChannelGroup>);
    let channel_groups_dialog = RwSignal::new(None::<TubeSubscriptionItem>);
    let bulk_group_dialog = RwSignal::new(None::<BulkGroupMode>);
    let confirm_bulk_unsub = RwSignal::new(false);
    let delete_all_open = RwSignal::new(false);

    let indexed: Memo<Vec<IndexedSubscription>> = Memo::new(move |_| {
        snapshot.with(|snap| match snap {
            Some(Ok(s)) => s
                .items
                .iter()
                .cloned()
                .map(IndexedSubscription::from_item)
                .collect(),
            _ => Vec::new(),
        })
    });

    let groups: Memo<Vec<TubeChannelGroup>> = Memo::new(move |_| {
        snapshot.with(|snap| match snap {
            Some(Ok(s)) => s.groups.clone(),
            _ => Vec::new(),
        })
    });

    // Single source of truth for group memberships: always derived from `groups` ONLY.
    let memberships: Memo<HashMap<String, Vec<String>>> =
        Memo::new(move |_| groups.with(|gs| build_group_membership_map(gs)));

    let group_names: Memo<HashMap<String, String>> = Memo::new(move |_| {
        groups.with(|gs| {
            gs.iter()
                .map(|g| (g.id.clone(), g.name.clone()))
                .collect::<HashMap<_, _>>()
        })
    });

    let filter_counts: Memo<SubscriptionFilterCounts> = Memo::new(move |_| {
        let now = now_unix_secs();
        indexed.with(|items| {
            memberships.with(|m| groups.with(|gs| compute_filter_counts(items, m, gs, now)))
        })
    });

    let filtered_indices: Memo<Vec<usize>> = Memo::new(move |_| {
        let active_filter = filter.get();
        let q = query.get();
        let active_sort = sort.get();
        let now = now_unix_secs();
        indexed.with(|items| {
            memberships
                .with(|m| filter_and_sort_indices(items, m, &active_filter, &q, active_sort, now))
        })
    });

    let visible_rows: Memo<Vec<IndexedSubscription>> = Memo::new(move |_| {
        let limit = render_limit.get();
        filtered_indices.with(|indices| {
            indexed.with(|items| {
                indices
                    .iter()
                    .take(limit)
                    .filter_map(|&idx| items.get(idx).cloned())
                    .collect()
            })
        })
    });

    let matching_ids: Memo<Vec<String>> = Memo::new(move |_| {
        filtered_indices.with(|indices| {
            indexed.with(|items| {
                indices
                    .iter()
                    .filter_map(|&idx| items.get(idx).map(|r| r.item.channel_id.clone()))
                    .collect()
            })
        })
    });

    let selected_matching_count: Memo<usize> = Memo::new(move |_| {
        selected.with(|sel| {
            if sel.is_empty() {
                return 0;
            }
            matching_ids.with(|ids| ids.iter().filter(|id| sel.contains(*id)).count())
        })
    });

    let all_matching_selected: Memo<bool> = Memo::new(move |_| {
        let total = matching_ids.with(Vec::len);
        total > 0 && selected_matching_count.get() == total
    });

    let some_matching_selected: Memo<bool> = Memo::new(move |_| {
        let matched = selected_matching_count.get();
        let total = matching_ids.with(Vec::len);
        matched > 0 && matched < total
    });

    let load_state: Memo<SnapshotLoadState> = Memo::new(move |_| {
        snapshot.with(|snap| match snap {
            None => SnapshotLoadState::Loading,
            Some(Err(msg)) => SnapshotLoadState::Error(msg.clone()),
            Some(Ok(_)) => SnapshotLoadState::Ready,
        })
    });

    let has_any_subs: Memo<bool> = Memo::new(move |_| indexed.with(|items| !items.is_empty()));
    let has_filtered_subs: Memo<bool> =
        Memo::new(move |_| filtered_indices.with(|ids| !ids.is_empty()));
    let has_selection: Memo<bool> = Memo::new(move |_| selected.with(|s| !s.is_empty()));

    let fetch_snapshot = move || {
        let next_seq = seq.get_value().wrapping_add(1);
        seq.set_value(next_seq);
        let has_data = snapshot.with_untracked(|s| matches!(s, Some(Ok(_))));
        if has_data {
            refreshing.set(true);
        }
        spawn_local(async move {
            let res =
                api_get::<TubeSubscriptionSnapshot>(&format!("{API}/subscriptions/snapshot")).await;
            if seq.try_get_value() != Some(next_seq) {
                return;
            }
            let _ = refreshing.try_set(false);
            match res {
                Ok(snap) => {
                    let live_ids: HashSet<String> =
                        snap.items.iter().map(|i| i.channel_id.clone()).collect();
                    let _ = selected.try_update(|sel| {
                        sel.retain(|id| live_ids.contains(id));
                    });
                    let _ = snapshot.try_set(Some(Ok(snap)));
                }
                Err(err) => {
                    let had_ok = snapshot
                        .try_with_untracked(|s| matches!(s, Some(Ok(_))))
                        .unwrap_or(false);
                    if had_ok {
                        tube.toast(
                            "bad",
                            format!("Couldn't refresh subscriptions: {}", err.message),
                        );
                    } else {
                        let _ = snapshot.try_set(Some(Err(err.message)));
                    }
                }
            }
        });
    };

    // Initial load on mount.
    fetch_snapshot();

    // Debounced live refresh when another tab or device mutates subscriptions over WebSocket.
    Effect::new(move |prev_rev: Option<u64>| {
        let rev = tube.subscriptions_revision.get();
        if prev_rev.is_none() || prev_rev == Some(rev) {
            return rev;
        }
        if mutating.get_untracked() {
            return rev;
        }
        let handle = Timeout::new(WS_REFRESH_DEBOUNCE_MS, move || {
            if mutating.try_get_untracked() == Some(false) {
                fetch_snapshot();
            }
        });
        ws_timer.set_value(Some(handle));
        rev
    });

    // Fall back to `All` whenever the active group filter no longer exists.
    Effect::new(move |_| {
        let active = filter.get();
        if let SubscriptionFilter::Group(gid) = active {
            let exists = groups.with(|gs| gs.iter().any(|g| g.id == gid));
            if !exists {
                filter.set(SubscriptionFilter::All);
            }
        }
    });

    // Reset progressive rendering window whenever query, filter, or sort changes.
    Effect::new(move |_| {
        query.track();
        filter.track();
        sort.track();
        render_limit.set(RENDER_PAGE_STEP);
    });

    // Clear multi-selection on Escape when no modal dialog is open.
    let esc_listener = StoredValue::new_local(None::<EventListener>);
    if let Some(window) = web_sys::window() {
        let listener = EventListener::new(&window, "keydown", move |ev| {
            let Some(kev) = ev.dyn_ref::<web_sys::KeyboardEvent>() else {
                return;
            };
            if kev.key() != "Escape" || any_modal_open() || active_element_is_text_field() {
                return;
            }
            let has_selection = selected
                .try_with_untracked(|s| !s.is_empty())
                .unwrap_or(false);
            if has_selection {
                kev.prevent_default();
                let _ = selected.try_update(HashSet::clear);
            }
        });
        esc_listener.set_value(Some(listener));
        on_cleanup(move || esc_listener.set_value(None));
    }

    on_cleanup(move || {
        search_timer.set_value(None);
        ws_timer.set_value(None);
    });

    let on_refresh_cb = Callback::new(move |()| fetch_snapshot());

    let apply_unsubscribe_ids = move |channel_ids: Vec<String>, clear_all_selection: bool| {
        if channel_ids.is_empty() || mutating.get_untracked() {
            return;
        }
        let is_bulk = channel_ids.len() > 1 || clear_all_selection;
        let tracked_ids = channel_ids.clone();
        if is_bulk {
            mutating.set(true);
        }
        pending_ids.update(|p| {
            for id in &tracked_ids {
                p.insert(id.clone());
            }
        });
        let req = TubeSubscriptionBulkRequest {
            action: TubeSubscriptionBulkAction::Unsubscribe,
            channel_ids,
        };
        spawn_local(async move {
            let result = api_post::<_, TubeSubscriptionBulkResult>(
                &format!("{API}/subscriptions/bulk"),
                &req,
            )
            .await;
            if is_bulk {
                let _ = mutating.try_set(false);
            }
            let _ = pending_ids.try_update(|p| {
                for id in &tracked_ids {
                    p.remove(id);
                }
            });
            let _ = confirm_bulk_unsub.try_set(false);
            match result {
                Ok(res) => {
                    let removed_ids: HashSet<String> = res
                        .removed
                        .iter()
                        .map(|item| item.channel_id.clone())
                        .collect();
                    let _ = snapshot.try_update(|snap| {
                        if let Some(Ok(s)) = snap {
                            if !removed_ids.is_empty() {
                                s.items.retain(|i| !removed_ids.contains(&i.channel_id));
                            }
                            s.groups = res.groups.clone();
                            s.total = s.items.len();
                        }
                    });
                    let _ = selected.try_update(|sel| {
                        if clear_all_selection {
                            sel.clear();
                        } else {
                            sel.retain(|id| !removed_ids.contains(id));
                        }
                    });
                    if !res.removed.is_empty() {
                        let msg = if res.removed.len() == 1 {
                            format!("Unsubscribed from {}", res.removed[0].display_name())
                        } else {
                            format!(
                                "Unsubscribed from {} channels",
                                format_thousands(res.removed.len())
                            )
                        };
                        spawn_undo_restore(
                            app,
                            tube,
                            msg,
                            res.removed,
                            false,
                            UNDO_TOAST_MS,
                            Some(on_refresh_cb),
                        );
                    } else {
                        tube.toast("ok", "Already unsubscribed");
                        fetch_snapshot();
                    }
                }
                Err(err) => {
                    tube.toast("bad", format!("Couldn't unsubscribe: {}", err.message));
                }
            }
        });
    };

    let on_unsubscribe_one = Callback::new(move |item: TubeSubscriptionItem| {
        apply_unsubscribe_ids(vec![item.channel_id], false);
    });

    let confirm_bulk_unsubscribe = Callback::new(move |()| {
        let ids: Vec<String> = selected.with_untracked(|s| s.iter().cloned().collect());
        apply_unsubscribe_ids(ids, true);
    });

    let confirm_delete_group = Callback::new(move |()| {
        let Some(group) = deleting_group.get_untracked() else {
            return;
        };
        if mutating.get_untracked() {
            return;
        }
        mutating.set(true);
        spawn_local(async move {
            let path = format!("{API}/groups/{}", encode_uri_component(&group.id));
            let res = api_delete::<serde_json::Value>(&path).await;
            let _ = mutating.try_set(false);
            match res {
                Ok(_) => {
                    let _ = deleting_group.try_set(None);
                    let _ = snapshot.try_update(|snap| {
                        if let Some(Ok(s)) = snap {
                            s.groups.retain(|g| g.id != group.id);
                        }
                    });
                    tube.toast("ok", format!("Deleted {}", group.name));
                }
                Err(err) => {
                    tube.toast("bad", format!("Couldn't delete group: {}", err.message));
                }
            }
        });
    });

    let on_group_saved = Callback::new(move |saved: TubeChannelGroup| {
        let from_selection = group_dialog
            .with_untracked(|m| m.as_ref().is_some_and(|d| d.initial_channel_ids.is_some()));
        group_dialog.set(None);
        if from_selection {
            selected.update(HashSet::clear);
        }
        snapshot.update(|snap| {
            if let Some(Ok(s)) = snap {
                if let Some(existing) = s.groups.iter_mut().find(|g| g.id == saved.id) {
                    *existing = saved.clone();
                } else {
                    s.groups.push(saved.clone());
                }
            }
        });
    });

    let replace_groups = Callback::new(move |next_groups: Vec<TubeChannelGroup>| {
        snapshot.update(|snap| {
            if let Some(Ok(s)) = snap {
                s.groups = next_groups;
            }
        });
    });

    let append_group = Callback::new(move |created: TubeChannelGroup| {
        snapshot.update(|snap| {
            if let Some(Ok(s)) = snap {
                if let Some(existing) = s.groups.iter_mut().find(|g| g.id == created.id) {
                    *existing = created;
                } else {
                    s.groups.push(created);
                }
            }
        });
    });

    let on_deleted_all = Callback::new(move |res: TubeDeleteAllSubscriptionsResult| {
        snapshot.update(|snap| {
            if let Some(Ok(s)) = snap {
                s.items.clear();
                s.total = 0;
                s.groups = res.groups.clone();
            }
        });
        selected.update(HashSet::clear);
        let removed_count = res.removed.len();
        let groups_deleted = res.groups_deleted > 0;
        let msg = if groups_deleted {
            format!(
                "Unsubscribed from {} {} and deleted {} {}",
                format_thousands(removed_count),
                plural(removed_count, "channel", "channels"),
                format_thousands(res.groups_deleted),
                plural(res.groups_deleted, "group", "groups")
            )
        } else {
            format!(
                "Unsubscribed from all {} {}",
                format_thousands(removed_count),
                plural(removed_count, "channel", "channels")
            )
        };
        spawn_undo_restore(
            app,
            tube,
            msg,
            res.removed,
            groups_deleted,
            DELETE_ALL_UNDO_TOAST_MS,
            Some(on_refresh_cb),
        );
    });

    let clear_filters = move |_| {
        search_timer.set_value(None);
        search_input.set(String::new());
        query.set(String::new());
        filter.set(SubscriptionFilter::All);
    };

    let settings_href = TubeView::Settings.to_href();
    let header_view: AnyView = view! {
        <header class="af-v2-page-head mh-tube-subs-head">
            <div class="af-v2-page-head-copy">
                <h1 class="af-v2-page-title">"Subscriptions"</h1>
                <p class="mh-tube-subs-sub">
                    {move || {
                        snapshot.with(|snap| match snap {
                            Some(Ok(s)) => {
                                let total = s.items.len();
                                let limit = if s.limit > 0 {
                                    s.limit
                                } else {
                                    TUBE_MAX_SUBSCRIPTIONS
                                };
                                let near_limit = limit > 0 && total * 10 >= limit * 9;
                                let at_limit = limit > 0 && total >= limit;
                                view! {
                                    <span>
                                        {format!(
                                            "{} of {} {}",
                                            format_thousands(total),
                                            format_thousands(limit),
                                            plural(limit, "channel", "channels")
                                        )}
                                    </span>
                                    {near_limit.then(|| {
                                        view! {
                                            <span class="af-v2-chip af-v2-chip--xs" data-tone="warn">
                                                {if at_limit { "Limit reached" } else { "Near limit" }}
                                            </span>
                                        }
                                    })}
                                }
                                    .into_any()
                            }
                            _ => view! { <span>"All of the channels you follow."</span> }.into_any(),
                        })
                    }}
                </p>
            </div>
            <div class="af-v2-toolbar mh-tube-subs-head-actions">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                    aria-label="Add channel"
                    title="Add channel"
                    disabled=move || mutating.get()
                    on:click=move |_| add_dialog_open.set(true)
                >
                    <Icon name=IconName::Plus class="af-icon--sm" />
                    <span class="mh-tube-subs-btn-label">"Add channel"</span>
                </button>
                <a
                    class="af-v2-btn af-v2-btn--sm"
                    href=settings_href.clone()
                    aria-label="Import subscriptions"
                    title="Import subscriptions"
                    on:click=go(app, settings_href.clone())
                >
                    <Icon name=IconName::ArrowUp class="af-icon--sm" />
                    <span class="mh-tube-subs-btn-label">"Import"</span>
                </a>
                <a
                    class="af-v2-btn af-v2-btn--sm"
                    href="/api/hub/tube/export"
                    download="mchub-youtube-export.json"
                    aria-label="Export subscriptions"
                    title="Export subscriptions"
                >
                    <Icon name=IconName::Download class="af-icon--sm" />
                    <span class="mh-tube-subs-btn-label">"Export"</span>
                </a>
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    aria-label="Refresh subscriptions"
                    title="Refresh subscriptions"
                    aria-busy=move || refreshing.get().to_string()
                    disabled=move || refreshing.get() || mutating.get()
                    on:click=move |_| fetch_snapshot()
                >
                    {move || {
                        if refreshing.get() {
                            view! { <Icon name=IconName::RefreshCw class="af-icon--sm mh-tube-subs-spin" /> }
                        } else {
                            view! { <Icon name=IconName::RefreshCw class="af-icon--sm" /> }
                        }
                    }}
                    <span class="mh-tube-subs-btn-label">
                        {move || if refreshing.get() { "Refreshing…" } else { "Refresh" }}
                    </span>
                </button>
            </div>
        </header>
    }
    .into_any();

    let dialogs_view: AnyView = view! {
        <Show when=move || add_dialog_open.get()>
            <AddChannelDialog
                on_close=Callback::new(move |()| add_dialog_open.set(false))
                on_added=on_refresh_cb
            />
        </Show>

        {move || {
            group_dialog.get().map(|mode| {
                let subs_list = snapshot.with_untracked(|s| match s {
                    Some(Ok(snap)) => snap.items.clone(),
                    _ => Vec::new(),
                });
                match mode.initial_channel_ids {
                    Some(ids) => view! {
                        <GroupDialog
                            group=mode.editing
                            subs=subs_list
                            initial_channel_ids=ids
                            on_close=Callback::new(move |()| group_dialog.set(None))
                            on_saved=on_group_saved
                        />
                    }
                        .into_any(),
                    None => view! {
                        <GroupDialog
                            group=mode.editing
                            subs=subs_list
                            on_close=Callback::new(move |()| group_dialog.set(None))
                            on_saved=on_group_saved
                        />
                    }
                        .into_any(),
                }
            })
        }}

        {move || {
            deleting_group.get().map(|group| {
                view! {
                    <ConfirmDialog
                        title=format!("Delete “{}”?", group.name)
                        title_id="mh-tube-subs-delete-group-title"
                        body="The group is removed. You stay subscribed to its channels."
                        confirm_label="Delete group"
                        busy=mutating
                        on_confirm=confirm_delete_group
                        on_close=Callback::new(move |()| deleting_group.set(None))
                    />
                }
            })
        }}

        {move || {
            channel_groups_dialog.get().map(|channel| {
                let current_groups = groups.get_untracked();
                let initial_group_ids = memberships.with_untracked(|m| {
                    m.get(&channel.channel_id).cloned().unwrap_or_default()
                });
                view! {
                    <ChannelGroupsDialog
                        channel=channel
                        groups=current_groups
                        initial_group_ids=initial_group_ids
                        on_close=Callback::new(move |()| channel_groups_dialog.set(None))
                        on_groups_updated=replace_groups
                        on_group_created=append_group
                        on_unsubscribe=on_unsubscribe_one
                    />
                }
            })
        }}

        {move || {
            bulk_group_dialog.get().map(|mode| {
                let counts_map = filter_counts.with_untracked(|c| c.by_group.clone());
                let current_groups: Vec<(TubeChannelGroup, usize)> = groups
                    .get_untracked()
                    .into_iter()
                    .map(|g| {
                        let cnt = counts_map.get(&g.id).copied().unwrap_or(0);
                        (g, cnt)
                    })
                    .collect();
                let selected_ids: Vec<String> =
                    selected.with_untracked(|s| s.iter().cloned().collect());
                let new_group_ids = selected_ids.clone();
                view! {
                    <BulkGroupPickDialog
                        mode=mode
                        groups=current_groups
                        selected_ids=selected_ids
                        on_close=Callback::new(move |()| bulk_group_dialog.set(None))
                        on_applied=replace_groups
                        on_new_group_from_selection=Callback::new(move |()| {
                            bulk_group_dialog.set(None);
                            group_dialog.set(Some(GroupDialogMode {
                                editing: None,
                                initial_channel_ids: Some(new_group_ids.clone()),
                            }));
                        })
                    />
                }
            })
        }}

        <Show when=move || confirm_bulk_unsub.get()>
            {move || {
                let count = selected.with(HashSet::len);
                view! {
                    <ConfirmDialog
                        title=format!(
                            "Unsubscribe from {} {}?",
                            format_thousands(count),
                            plural(count, "channel", "channels")
                        )
                        title_id="mh-tube-subs-bulk-unsub-title"
                        body="They'll be removed from your subscriptions feed. You can undo this right away."
                        confirm_label=format!(
                            "Unsubscribe ({})",
                            format_thousands(count)
                        )
                        busy=mutating
                        on_confirm=confirm_bulk_unsubscribe
                        on_close=Callback::new(move |()| confirm_bulk_unsub.set(false))
                    />
                }
            }}
        </Show>

        <Show when=move || delete_all_open.get()>
            {move || {
                let total = indexed.with_untracked(Vec::len);
                let group_count = groups.with_untracked(Vec::len);
                view! {
                    <DeleteAllSubscriptionsDialog
                        total=total
                        group_count=group_count
                        on_close=Callback::new(move |()| delete_all_open.set(false))
                        on_deleted=on_deleted_all
                        on_conflict_refresh=on_refresh_cb
                    />
                }
            }}
        </Show>
    }
    .into_any();

    view! {
        <div
            class="mh-tube-subs-page"
            data-has-selection=move || has_selection.get().to_string()
        >
            {header_view}

            <Show when=move || {
                snapshot.with(|s| matches!(s, Some(Ok(snap)) if snap.enrichment_degraded))
            }>
                <Callout
                    tone="warn"
                    title="Channel details are temporarily unavailable"
                    body="Your subscriptions are safe and still listed below. Names, avatars, or recent upload times may finish loading later."
                />
            </Show>

            {move || match load_state.get() {
                SnapshotLoadState::Loading => view! { <SubscriptionsSkeleton /> }.into_any(),
                SnapshotLoadState::Error(msg) => {
                    view! {
                        <Callout
                            tone="bad"
                            title="Couldn't load your subscriptions"
                            body=msg
                        >
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| fetch_snapshot()
                            >
                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                "Retry"
                            </button>
                        </Callout>
                    }
                        .into_any()
                }
                SnapshotLoadState::Ready => {
                    let empty_settings_href = TubeView::Settings.to_href();
                    let groups_strip_view: AnyView = view! {
                        <section
                            class="mh-tube-subs-groups"
                            aria-labelledby="mh-tube-subs-groups-title"
                        >
                            <div class="mh-tube-subs-groups-head">
                                <div class="mh-tube-subs-groups-copy">
                                    <h2 id="mh-tube-subs-groups-title" class="mh-tube-subs-groups-title">
                                        "Channel groups"
                                        <span class="af-v2-chip af-v2-chip--xs">
                                            {move || format_thousands(groups.with(Vec::len))}
                                        </span>
                                    </h2>
                                    <Show when=move || groups.with(Vec::is_empty)>
                                        <p class="mh-tube-subs-groups-hint">
                                            "Group channels like folders to filter your feed."
                                        </p>
                                    </Show>
                                </div>
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    disabled=move || mutating.get()
                                    on:click=move |_| {
                                        group_dialog.set(Some(GroupDialogMode {
                                            editing: None,
                                            initial_channel_ids: None,
                                        }));
                                    }
                                >
                                    <Icon name=IconName::Plus class="af-icon--sm" />
                                    "New group"
                                </button>
                            </div>
                            <Show when=move || !groups.with(Vec::is_empty)>
                                <ul class="mh-tube-subs-groups-list">
                                    {move || {
                                        let counts_map = filter_counts.with(|c| c.by_group.clone());
                                        groups
                                            .get()
                                            .into_iter()
                                            .map(|g| {
                                                let count =
                                                    counts_map.get(&g.id).copied().unwrap_or(0);
                                                let feed_href = TubeView::Feed {
                                                    group_id: Some(g.id.clone()),
                                                }
                                                .to_href();
                                                let edit_g = g.clone();
                                                let del_g = g.clone();
                                                view! {
                                                    <li class="mh-tube-subs-group-card">
                                                        <a
                                                            class="mh-tube-subs-group-link"
                                                            href=feed_href.clone()
                                                            title=format!("Open {} feed", g.name)
                                                            on:click=go(app, feed_href)
                                                        >
                                                            <span class="mh-tube-subs-group-name">
                                                                {g.name.clone()}
                                                            </span>
                                                            <span class="mh-tube-subs-group-count">
                                                                {format_thousands(count)}
                                                            </span>
                                                        </a>
                                                        <span class="mh-tube-subs-group-card-actions">
                                                            <button
                                                                type="button"
                                                                class="af-v2-icon-btn"
                                                                aria-label=format!("Edit {}", g.name)
                                                                title="Edit group"
                                                                disabled=move || mutating.get()
                                                                on:click=move |_| {
                                                                    group_dialog.set(Some(GroupDialogMode {
                                                                        editing: Some(edit_g.clone()),
                                                                        initial_channel_ids: None,
                                                                    }));
                                                                }
                                                            >
                                                                <Icon name=IconName::Pencil class="af-icon--sm" />
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="af-v2-icon-btn"
                                                                aria-label=format!("Delete {}", g.name)
                                                                title="Delete group"
                                                                disabled=move || mutating.get()
                                                                on:click=move |_| {
                                                                    deleting_group.set(Some(del_g.clone()));
                                                                }
                                                            >
                                                                <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                            </button>
                                                        </span>
                                                    </li>
                                                }
                                            })
                                            .collect_view()
                                    }}
                                </ul>
                            </Show>
                        </section>
                    }
                    .into_any();

                    view! {
                        {groups_strip_view}

                        {move || {
                            if !has_any_subs.get() {
                                let href = empty_settings_href.clone();
                                view! {
                                    <EmptyState
                                        icon=IconName::TvMinimalPlay
                                        title="No subscriptions yet"
                                        hint="Add a channel by URL or handle, search YouTube, or import your subscriptions from Google Takeout, NewPipe or Piped."
                                    >
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn-primary"
                                            on:click=move |_| add_dialog_open.set(true)
                                        >
                                            <Icon name=IconName::Plus class="af-icon--sm" />
                                            "Add channel"
                                        </button>
                                        <a
                                            class="af-v2-btn"
                                            href=href.clone()
                                            on:click=go(app, href)
                                        >
                                            <Icon name=IconName::ArrowUp class="af-icon--sm" />
                                            "Import subscriptions"
                                        </a>
                                    </EmptyState>
                                }
                                    .into_any()
                            } else {
                                let controls_row_view: AnyView = view! {
                                    <div class="mh-tube-subs-controls-row">
                                        <label
                                            class="mh-tube-subs-select-all"
                                            title=move || {
                                                if all_matching_selected.get() {
                                                    "Deselect all matching channels"
                                                } else {
                                                    "Select all matching channels"
                                                }
                                            }
                                        >
                                            <input
                                                type="checkbox"
                                                class="mh-tube-subs-check"
                                                aria-label=move || {
                                                    if all_matching_selected.get() {
                                                        "Deselect all matching channels"
                                                    } else {
                                                        "Select all matching channels"
                                                    }
                                                }
                                                prop:checked=move || all_matching_selected.get()
                                                prop:indeterminate=move || some_matching_selected.get()
                                                disabled=move || {
                                                    mutating.get() || matching_ids.with(Vec::is_empty)
                                                }
                                                on:change=move |_| {
                                                    let ids = matching_ids.get_untracked();
                                                    if all_matching_selected.get_untracked() {
                                                        selected.update(|sel| {
                                                            for id in &ids {
                                                                sel.remove(id);
                                                            }
                                                        });
                                                    } else {
                                                        selected.update(|sel| {
                                                            for id in ids {
                                                                sel.insert(id);
                                                            }
                                                        });
                                                    }
                                                }
                                            />
                                        </label>

                                        <div class="af-v2-search mh-tube-subs-search">
                                            <label class="af-sr-only" for="mh-tube-subs-search">
                                                "Search subscriptions"
                                            </label>
                                            <Icon
                                                name=IconName::Search
                                                class="af-icon--sm af-v2-search-icon"
                                            />
                                            <input
                                                id="mh-tube-subs-search"
                                                class="af-v2-input af-v2-input--affix"
                                                type="search"
                                                placeholder="Search channels"
                                                autocomplete="off"
                                                maxlength="200"
                                                prop:value=move || search_input.get()
                                                on:input=move |ev| {
                                                    let val = event_target_value(&ev);
                                                    search_input.set(val.clone());
                                                    let handle = Timeout::new(
                                                        SEARCH_DEBOUNCE_MS,
                                                        move || {
                                                            let next = val.trim().to_string();
                                                            if query
                                                                .try_get_untracked()
                                                                .is_some_and(|q| q != next)
                                                            {
                                                                let _ = query.try_set(next);
                                                            }
                                                        },
                                                    );
                                                    search_timer.set_value(Some(handle));
                                                }
                                            />
                                            <Show when=move || !search_input.with(String::is_empty)>
                                                <button
                                                    type="button"
                                                    class="af-v2-input-affix"
                                                    aria-label="Clear search"
                                                    on:click=move |_| {
                                                        search_timer.set_value(None);
                                                        search_input.set(String::new());
                                                        query.set(String::new());
                                                    }
                                                >
                                                    <Icon name=IconName::X class="af-icon--sm" />
                                                </button>
                                            </Show>
                                        </div>
                                    </div>
                                }
                                .into_any();

                                let chips_bar_view: AnyView = view! {
                                    <div
                                        class="mh-tube-group-bar mh-tube-subs-chips"
                                        role="group"
                                        aria-label="Filter subscriptions"
                                    >
                                        <button
                                            type="button"
                                            aria-pressed=move || {
                                                (filter.get() == SubscriptionFilter::All)
                                                    .to_string()
                                            }
                                            on:click=move |_| {
                                                filter.set(SubscriptionFilter::All);
                                            }
                                        >
                                            "All"
                                            <span class="mh-tube-subs-chip-count">
                                                {move || {
                                                    format_thousands(
                                                        filter_counts.with(|c| c.all),
                                                    )
                                                }}
                                            </span>
                                        </button>
                                        <button
                                            type="button"
                                            aria-pressed=move || {
                                                (filter.get() == SubscriptionFilter::Ungrouped)
                                                    .to_string()
                                            }
                                            on:click=move |_| {
                                                filter.set(SubscriptionFilter::Ungrouped);
                                            }
                                        >
                                            "Ungrouped"
                                            <span class="mh-tube-subs-chip-count">
                                                {move || {
                                                    format_thousands(
                                                        filter_counts.with(|c| c.ungrouped),
                                                    )
                                                }}
                                            </span>
                                        </button>
                                        <button
                                            type="button"
                                            aria-pressed=move || {
                                                (filter.get() == SubscriptionFilter::Inactive)
                                                    .to_string()
                                            }
                                            on:click=move |_| {
                                                filter.set(SubscriptionFilter::Inactive);
                                            }
                                        >
                                            "Inactive 6mo+"
                                            <span class="mh-tube-subs-chip-count">
                                                {move || {
                                                    format_thousands(
                                                        filter_counts.with(|c| c.inactive),
                                                    )
                                                }}
                                            </span>
                                        </button>
                                        {move || {
                                            let by_group =
                                                filter_counts.with(|c| c.by_group.clone());
                                            groups
                                                .get()
                                                .into_iter()
                                                .map(|g| {
                                                    let gid_press = g.id.clone();
                                                    let gid_click = g.id.clone();
                                                    let count = by_group
                                                        .get(&g.id)
                                                        .copied()
                                                        .unwrap_or(0);
                                                    view! {
                                                        <button
                                                            type="button"
                                                            aria-pressed=move || {
                                                                filter
                                                                    .with(|f| {
                                                                        matches!(
                                                                            f,
                                                                            SubscriptionFilter::Group(id)
                                                                                if id == &gid_press
                                                                        )
                                                                    })
                                                                    .to_string()
                                                            }
                                                            on:click=move |_| {
                                                                filter.set(
                                                                    SubscriptionFilter::Group(
                                                                        gid_click.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        >
                                                            <span class="mh-tube-subs-chip-label">{g.name}</span>
                                                            <span class="mh-tube-subs-chip-count">
                                                                {format_thousands(count)}
                                                            </span>
                                                        </button>
                                                    }
                                                })
                                                .collect_view()
                                        }}
                                    </div>
                                }
                                .into_any();

                                let bulk_bar_view: AnyView = view! {
                                    <Show when=move || has_selection.get()>
                                        <div
                                            class="mh-tube-subs-bulk-bar"
                                            role="region"
                                            aria-label="Bulk actions"
                                        >
                                            <div class="mh-tube-subs-bulk-info">
                                                <span>
                                                    {move || {
                                                        format!(
                                                            "{} selected",
                                                            format_thousands(selected.with(HashSet::len))
                                                        )
                                                    }}
                                                </span>
                                                {move || {
                                                    let sel_count = selected.with(HashSet::len);
                                                    let match_sel = selected_matching_count.get();
                                                    let hidden_sel = sel_count.saturating_sub(match_sel);
                                                    (hidden_sel > 0).then(|| {
                                                        view! {
                                                            <span class="mh-tube-subs-bulk-hidden">
                                                                {format!(
                                                                    "· {} hidden by filter",
                                                                    format_thousands(hidden_sel)
                                                                )}
                                                            </span>
                                                        }
                                                    })
                                                }}
                                                {move || {
                                                    let match_sel = selected_matching_count.get();
                                                    let match_total = matching_ids.with(Vec::len);
                                                    (match_total > match_sel).then(|| {
                                                        view! {
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--xs"
                                                                disabled=move || mutating.get()
                                                                on:click=move |_| {
                                                                    let ids = matching_ids.get_untracked();
                                                                    selected.update(|sel| {
                                                                        for id in ids {
                                                                            sel.insert(id);
                                                                        }
                                                                    });
                                                                }
                                                            >
                                                                {format!(
                                                                    "Select all {} matching",
                                                                    format_thousands(match_total)
                                                                )}
                                                            </button>
                                                        }
                                                    })
                                                }}
                                            </div>
                                            <div class="mh-tube-subs-bulk-actions">
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--sm"
                                                    disabled=move || mutating.get()
                                                    on:click=move |_| {
                                                        bulk_group_dialog.set(Some(BulkGroupMode::Add));
                                                    }
                                                >
                                                    <Icon name=IconName::Tag class="af-icon--sm" />
                                                    "Add to group"
                                                </button>
                                                <Show when=move || !groups.with(Vec::is_empty)>
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        disabled=move || mutating.get()
                                                        on:click=move |_| {
                                                            bulk_group_dialog.set(Some(BulkGroupMode::Remove));
                                                        }
                                                    >
                                                        "Remove from group"
                                                    </button>
                                                </Show>
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--sm"
                                                    data-tone="bad"
                                                    disabled=move || mutating.get()
                                                    on:click=move |_| {
                                                        let ids: Vec<String> = selected
                                                            .with_untracked(|s| {
                                                                s.iter().cloned().collect()
                                                            });
                                                        if ids.len() == 1 {
                                                            apply_unsubscribe_ids(ids, true);
                                                        } else if ids.len() > 1 {
                                                            confirm_bulk_unsub.set(true);
                                                        }
                                                    }
                                                >
                                                    <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                    {move || {
                                                        format!(
                                                            "Unsubscribe ({})",
                                                            format_thousands(selected.with(HashSet::len))
                                                        )
                                                    }}
                                                </button>
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--sm"
                                                    data-variant="ghost"
                                                    disabled=move || mutating.get()
                                                    on:click=move |_| {
                                                        selected.update(HashSet::clear);
                                                    }
                                                >
                                                    "Clear"
                                                </button>
                                            </div>
                                        </div>
                                    </Show>
                                }
                                .into_any();

                                view! {
                                    <div class="mh-tube-subs-controls">
                                        {controls_row_view}
                                        {chips_bar_view}
                                    </div>

                                    {bulk_bar_view}

                                    <div class="mh-tube-subs-status">
                                        <span
                                            class=move || {
                                                if filtered_indices.with(Vec::is_empty) {
                                                    "af-sr-only"
                                                } else {
                                                    ""
                                                }
                                            }
                                            role="status"
                                            aria-live="polite"
                                        >
                                            {move || {
                                                let total_matching = filtered_indices.with(Vec::len);
                                                let shown = total_matching.min(render_limit.get());
                                                if total_matching == 0 {
                                                    "No channels match your filters".to_string()
                                                } else if shown < total_matching {
                                                    format!(
                                                        "Showing {} of {} {}",
                                                        format_thousands(shown),
                                                        format_thousands(total_matching),
                                                        plural(total_matching, "channel", "channels")
                                                    )
                                                } else {
                                                    format!(
                                                        "Showing all {} {}",
                                                        format_thousands(total_matching),
                                                        plural(total_matching, "channel", "channels")
                                                    )
                                                }
                                            }}
                                        </span>
                                        <select
                                            class="af-v2-select mh-tube-subs-sort"
                                            aria-label="Sort subscriptions"
                                            prop:value=move || sort.get().as_str()
                                            on:change=move |ev| {
                                                sort.set(SubscriptionSort::parse(
                                                    &event_target_value(&ev),
                                                ));
                                            }
                                        >
                                            {SubscriptionSort::ALL
                                                .into_iter()
                                                .map(|opt| {
                                                    view! {
                                                        <option
                                                            value=opt.as_str()
                                                            prop:selected=move || sort.get() == opt
                                                        >
                                                            {opt.label()}
                                                        </option>
                                                    }
                                                })
                                                .collect_view()}
                                        </select>
                                    </div>

                                    {move || {
                                        if !has_filtered_subs.get() {
                                            view! {
                                                <EmptyState
                                                    icon=IconName::Search
                                                    title="No channels match"
                                                    hint="Try a different search or clear your active filter."
                                                >
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        on:click=clear_filters
                                                    >
                                                        "Clear filters"
                                                    </button>
                                                </EmptyState>
                                            }
                                                .into_any()
                                        } else {
                                            view! {
                                                <div class="mh-tube-subs-list" role="list">
                                                    <For
                                                        each=move || visible_rows.get()
                                                        key=|row| {
                                                            (
                                                                row.item.channel_id.clone(),
                                                                row.item.name.clone(),
                                                                row.item.handle.clone(),
                                                                row.item.avatar_url.clone(),
                                                                row.item.verified,
                                                                row.item.last_upload_at.clone(),
                                                            )
                                                        }
                                                        let:row
                                                    >
                                                        <SubscriptionRow
                                                            item=row.item
                                                            selected=selected
                                                            memberships=memberships
                                                            group_names=group_names
                                                            mutating=mutating
                                                            pending_ids=pending_ids
                                                            on_open_groups=Callback::new(move |item| {
                                                                channel_groups_dialog.set(Some(item));
                                                            })
                                                            on_unsubscribe=on_unsubscribe_one
                                                        />
                                                    </For>
                                                </div>

                                                {move || {
                                                    let total_matching = filtered_indices.with(Vec::len);
                                                    let limit = render_limit.get();
                                                    (total_matching > limit).then(|| {
                                                        let remaining = total_matching.saturating_sub(limit);
                                                        let next_batch = remaining.min(RENDER_PAGE_STEP);
                                                        view! {
                                                            <div class="mh-tube-subs-more">
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                    on:click=move |_| {
                                                                        render_limit.update(|n| {
                                                                            *n = n.saturating_add(RENDER_PAGE_STEP);
                                                                        });
                                                                    }
                                                                >
                                                                    {format!(
                                                                        "Show {} more ({} remaining)",
                                                                        format_thousands(next_batch),
                                                                        format_thousands(remaining)
                                                                    )}
                                                                </button>
                                                            </div>
                                                        }
                                                    })
                                                }}
                                            }
                                                .into_any()
                                        }
                                    }}

                                    <section
                                        class="mh-tube-subs-danger"
                                        aria-labelledby="mh-tube-subs-danger-title"
                                    >
                                        <div class="mh-tube-subs-danger-copy">
                                            <h2 id="mh-tube-subs-danger-title" class="mh-tube-subs-danger-title">
                                                "Danger zone"
                                            </h2>
                                            <p class="mh-tube-subs-danger-hint">
                                                "Clear every channel from your subscriptions list. You can download a JSON backup first or undo right after."
                                            </p>
                                        </div>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-tone="bad"
                                            disabled=move || mutating.get()
                                            on:click=move |_| delete_all_open.set(true)
                                        >
                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                            "Unsubscribe from all channels…"
                                        </button>
                                    </section>
                                }
                                    .into_any()
                            }
                        }}
                    }
                        .into_any()
                }
            }}

            {dialogs_view}
        </div>
    }
}

#[component]
fn SubscriptionsSkeleton() -> impl IntoView {
    view! {
        <div class="mh-tube-subs-skel-wrap" aria-busy="true" aria-label="Loading subscriptions">
            <div class="mh-tube-subs-skel-bar">
                <span class="af-v2-skeleton mh-tube-subs-skel-bar-title"></span>
                <span class="af-v2-skeleton mh-tube-subs-skel-btn"></span>
            </div>
            <div class="mh-tube-subs-skel-controls">
                <span class="af-v2-skeleton mh-tube-subs-skel-search"></span>
                <div class="mh-tube-subs-skel-chips">
                    <span class="af-v2-skeleton mh-tube-subs-skel-chip"></span>
                    <span class="af-v2-skeleton mh-tube-subs-skel-chip"></span>
                    <span class="af-v2-skeleton mh-tube-subs-skel-chip"></span>
                </div>
            </div>
            <div class="mh-tube-subs-list">
                {(0..SKELETON_ROW_COUNT)
                    .map(|_| {
                        view! {
                            <div class="mh-tube-subs-skel-row">
                                <span class="af-v2-skeleton mh-tube-subs-skel-check"></span>
                                <span class="af-v2-skeleton mh-tube-subs-skel-avatar"></span>
                                <div class="mh-tube-subs-skel-copy">
                                    <span class="af-v2-skeleton mh-tube-subs-skel-title"></span>
                                    <span class="af-v2-skeleton mh-tube-subs-skel-meta"></span>
                                </div>
                                <span class="af-v2-skeleton mh-tube-subs-skel-btn"></span>
                            </div>
                        }
                    })
                    .collect_view()}
            </div>
        </div>
    }
}

#[component]
fn SubscriptionRow(
    item: TubeSubscriptionItem,
    selected: RwSignal<HashSet<String>>,
    memberships: Memo<HashMap<String, Vec<String>>>,
    group_names: Memo<HashMap<String, String>>,
    mutating: RwSignal<bool>,
    pending_ids: RwSignal<HashSet<String>>,
    on_open_groups: Callback<TubeSubscriptionItem>,
    on_unsubscribe: Callback<TubeSubscriptionItem>,
) -> impl IntoView {
    let app = crate::app();
    let channel_id = item.channel_id.clone();
    let display_name = item.display_name().to_string();
    let channel_href = tube_channel_href(&channel_id);

    let sel_id = channel_id.clone();
    let is_selected = Memo::new(move |_| selected.with(|s| s.contains(&sel_id)));
    let busy_id = channel_id.clone();
    let row_busy = Memo::new(move |_| mutating.get() || pending_ids.with(|p| p.contains(&busy_id)));
    let toggle_id = channel_id.clone();
    let row_groups_id = channel_id.clone();

    let avatar_url = item
        .avatar_url
        .clone()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());
    let img_failed = RwSignal::new(false);
    let initials_text = channel_initials(&display_name);

    let mut primary_parts: Vec<String> = Vec::with_capacity(2);
    if let Some(handle) = item
        .handle
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case(&display_name))
    {
        primary_parts.push(handle.to_string());
    }
    if let Some(last_upload) = item
        .last_upload_at
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let rel = fmt_relative_time(last_upload);
        if rel != "—" {
            primary_parts.push(format!("Last upload {rel}"));
        }
    }
    let primary_meta = primary_parts.join(" · ");
    let sub_label = format_month_year(&item.subscribed_at).map(|m| format!("Subscribed {m}"));

    let item_for_groups = item.clone();
    let item_for_more = item.clone();
    let item_for_unsub = item.clone();

    view! {
        <div
            class="mh-tube-subs-row"
            role="listitem"
            data-selected=move || is_selected.get().to_string()
        >
            <label class="mh-tube-subs-row-check">
                <input
                    type="checkbox"
                    class="mh-tube-subs-check"
                    aria-label=format!("Select {display_name}")
                    prop:checked=move || is_selected.get()
                    disabled=move || row_busy.get()
                    on:change=move |_| {
                        selected.update(|s| {
                            if !s.remove(&toggle_id) {
                                s.insert(toggle_id.clone());
                            }
                        });
                    }
                />
            </label>

            <a
                class="mh-tube-subs-avatar-link"
                href=channel_href.clone()
                tabindex="-1"
                aria-hidden="true"
                on:click=go(app, channel_href.clone())
            >
                {move || match (&avatar_url, img_failed.get()) {
                    (Some(url), false) => view! {
                        <img
                            class="mh-tube-subs-avatar"
                            src=url.clone()
                            alt=""
                            width="40"
                            height="40"
                            loading="lazy"
                            decoding="async"
                            on:error=move |_| img_failed.set(true)
                        />
                    }
                        .into_any(),
                    _ => view! {
                        <span class="mh-tube-subs-avatar-fallback" aria-hidden="true">
                            {initials_text.clone()}
                        </span>
                    }
                        .into_any(),
                }}
            </a>

            <div class="mh-tube-subs-main">
                <a
                    class="mh-tube-card-title mh-tube-subs-name"
                    href=channel_href.clone()
                    on:click=go(app, channel_href)
                >
                    <span class="mh-tube-subs-name-text">{display_name.clone()}</span>
                    {item.verified.then(verified_badge)}
                </a>
                {(!primary_meta.is_empty() || sub_label.is_some()).then(|| {
                    let has_primary = !primary_meta.is_empty();
                    view! {
                        <div class="mh-tube-card-meta mh-tube-subs-meta">
                            {has_primary.then(|| view! { <span>{primary_meta.clone()}</span> })}
                            {sub_label.clone().map(|sub| {
                                view! { <span class="mh-tube-subs-meta-sub">{sub}</span> }
                            })}
                        </div>
                    }
                })}
            </div>

            {move || {
                let gids = memberships.with(|m| m.get(&row_groups_id).cloned().unwrap_or_default());
                let resolved: Vec<String> = group_names.with(|names| {
                    gids.iter()
                        .filter_map(|id| names.get(id).cloned())
                        .collect()
                });
                (!resolved.is_empty()).then(|| {
                    let extra = resolved.len().saturating_sub(2);
                    view! {
                        <div class="mh-tube-subs-row-groups">
                            {resolved
                                .into_iter()
                                .take(2)
                                .map(|name| {
                                    let chip_title = name.clone();
                                    view! {
                                        <span class="af-v2-chip af-v2-chip--xs" title=chip_title>
                                            <span class="mh-tube-subs-chip-label">{name}</span>
                                        </span>
                                    }
                                })
                                .collect_view()}
                            {(extra > 0).then(|| {
                                view! {
                                    <span class="af-v2-chip af-v2-chip--xs" data-tone="idle">
                                        {format!("+{extra}")}
                                    </span>
                                }
                            })}
                        </div>
                    }
                })
            }}

            <div class="mh-tube-subs-row-actions">
                <div class="mh-tube-subs-row-actions-desktop">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        aria-label=format!("Manage groups for {display_name}")
                        disabled=move || row_busy.get()
                        on:click=move |_| on_open_groups.run(item_for_groups.clone())
                    >
                        <Icon name=IconName::Tag class="af-icon--sm" />
                        "Groups"
                    </button>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm mh-tube-subs-unsub-btn"
                        data-variant="ghost"
                        aria-label=format!("Unsubscribe from {display_name}")
                        title="Unsubscribe"
                        disabled=move || row_busy.get()
                        on:click=move |_| on_unsubscribe.run(item_for_unsub.clone())
                    >
                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                        "Unsubscribe"
                    </button>
                </div>
                <button
                    type="button"
                    class="af-v2-icon-btn mh-tube-subs-row-more"
                    aria-label=format!("Manage {display_name}")
                    title=format!("Manage {display_name}")
                    disabled=move || row_busy.get()
                    on:click=move |_| on_open_groups.run(item_for_more.clone())
                >
                    <Icon name=IconName::MoreHorizontal />
                </button>
            </div>
        </div>
    }
}

#[component]
fn AddChannelDialog(on_close: Callback<()>, on_added: Callback<()>) -> impl IntoView {
    let tube = tube();
    let input = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() {
            return;
        }
        let raw = input.get_untracked();
        let Some(target) = parse_add_channel_input(&raw) else {
            error.set(Some(
                "Enter a YouTube channel URL, @handle, or UC… channel ID.".to_string(),
            ));
            return;
        };
        busy.set(true);
        error.set(None);

        spawn_local(async move {
            let subscribe_plan: Result<(String, Option<TubeChannelDetail>), String> = match target {
                ChannelInputTarget::ResolveUrl(url) => {
                    let resolve_path = format!("{API}/resolve?url={}", encode_uri_component(&url));
                    match api_get::<TubeResolveResponse>(&resolve_path).await {
                        Ok(resolved) if resolved.kind == "channel" => {
                            let cid = resolved.id;
                            let detail_path =
                                format!("{API}/channel/{}", encode_uri_component(&cid));
                            let detail = api_get::<TubeChannelDetail>(&detail_path).await.ok();
                            Ok((cid, detail))
                        }
                        Ok(_) => Err("That link isn't a YouTube channel.".to_string()),
                        Err(err) => Err(err.message),
                    }
                }
                ChannelInputTarget::Handle(handle) => {
                    let detail_path = format!("{API}/channel/{}", encode_uri_component(&handle));
                    match api_get::<TubeChannelDetail>(&detail_path).await {
                        Ok(detail) => {
                            let cid = detail.channel.channel_id.clone();
                            if cid.is_empty() {
                                Err("Couldn't resolve that handle to a channel.".to_string())
                            } else {
                                Ok((cid, Some(detail)))
                            }
                        }
                        Err(err) => Err(err.message),
                    }
                }
                ChannelInputTarget::ChannelId(cid) => {
                    let detail_path = format!("{API}/channel/{}", encode_uri_component(&cid));
                    let detail = api_get::<TubeChannelDetail>(&detail_path).await.ok();
                    Ok((cid, detail))
                }
            };

            let (channel_id, detail) = match subscribe_plan {
                Ok(plan) => plan,
                Err(msg) => {
                    let _ = busy.try_set(false);
                    let _ = error.try_set(Some(msg));
                    return;
                }
            };

            let (body, label) = match detail {
                Some(d) => {
                    let ch = d.channel;
                    let label = if !ch.name.trim().is_empty() {
                        ch.name.trim().to_string()
                    } else if let Some(h) = ch
                        .handle
                        .as_deref()
                        .map(str::trim)
                        .filter(|h| !h.is_empty())
                    {
                        h.to_string()
                    } else {
                        channel_id.clone()
                    };
                    let body = serde_json::json!({
                        "name": ch.name,
                        "handle": ch.handle,
                        "avatar_url": ch.avatar_url,
                        "verified": ch.verified,
                    });
                    (body, label)
                }
                None => (serde_json::json!({}), channel_id.clone()),
            };

            let put_path = format!("{API}/subscriptions/{}", encode_uri_component(&channel_id));
            let res = api_put::<_, serde_json::Value>(&put_path, &body).await;
            let _ = busy.try_set(false);
            match res {
                Ok(_) => {
                    tube.toast("ok", format!("Subscribed to {label}"));
                    let _ = on_added.try_run(());
                    let _ = on_close.try_run(());
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <TubeDialog
            title="Add channel"
            title_id="mh-tube-subs-add-title"
            on_close=on_close
        >
            <form class="mh-drawer-form" on:submit=submit>
                <div class="mh-dialog-body">
                    <label class="af-v2-field">
                        <span class="af-v2-label">"Channel URL, @handle, or ID"</span>
                        <input
                            class="af-v2-input"
                            type="text"
                            placeholder="https://youtube.com/@channel or UC…"
                            autocomplete="off"
                            disabled=move || busy.get()
                            prop:value=move || input.get()
                            on:input=move |ev| {
                                input.set(event_target_value(&ev));
                                error.set(None);
                            }
                        />
                        <span class="af-v2-hint">
                            "Paste a YouTube channel link, @handle, or 24-character UC channel ID."
                        </span>
                    </label>
                    {move || {
                        error.get().map(|msg| {
                            view! {
                                <p class="mh-tube-subs-dialog-err" role="alert">{msg}</p>
                            }
                        })
                    }}
                </div>
                <div class="mh-dialog-foot">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        disabled=move || busy.get()
                        on:click=move |_| on_close.run(())
                    >
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                        disabled=move || busy.get() || input.with(|s| s.trim().is_empty())
                    >
                        {move || if busy.get() { "Subscribing…" } else { "Subscribe" }}
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

#[component]
fn ChannelGroupsDialog(
    channel: TubeSubscriptionItem,
    groups: Vec<TubeChannelGroup>,
    initial_group_ids: Vec<String>,
    on_close: Callback<()>,
    on_groups_updated: Callback<Vec<TubeChannelGroup>>,
    on_group_created: Callback<TubeChannelGroup>,
    on_unsubscribe: Callback<TubeSubscriptionItem>,
) -> impl IntoView {
    let tube = tube();
    let display_name = channel.display_name().to_string();
    let channel_id = channel.channel_id.clone();

    let local_groups = RwSignal::new(groups);
    let initial_set = StoredValue::new(
        initial_group_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<String>>(),
    );
    let checked = RwSignal::new(initial_group_ids.into_iter().collect::<BTreeSet<String>>());
    let new_group_name = RwSignal::new(String::new());
    let creating = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    let cid_create = channel_id.clone();
    let create_group = move || {
        let name = new_group_name.get_untracked().trim().to_string();
        if name.is_empty() || creating.get_untracked() || busy.get_untracked() {
            return;
        }
        creating.set(true);
        error.set(None);
        let req = TubeChannelGroupRequest {
            name,
            channel_ids: vec![cid_create.clone()],
        };
        spawn_local(async move {
            let res = api_post::<_, TubeChannelGroup>(&format!("{API}/groups"), &req).await;
            let _ = creating.try_set(false);
            match res {
                Ok(saved) => {
                    let _ = new_group_name.try_set(String::new());
                    let _ = initial_set.try_update_value(|s| {
                        s.insert(saved.id.clone());
                    });
                    let _ = checked.try_update(|s| {
                        s.insert(saved.id.clone());
                    });
                    let _ = local_groups.try_update(|list| list.push(saved.clone()));
                    tube.toast("ok", format!("Created {}", saved.name));
                    let _ = on_group_created.try_run(saved);
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };

    let cid_submit = channel_id.clone();
    let name_submit = display_name.clone();
    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() || creating.get_untracked() {
            return;
        }
        let current = checked.get_untracked();
        let (to_add, to_remove): (Vec<String>, Vec<String>) = initial_set.with_value(|init| {
            let add = current.difference(init).cloned().collect();
            let rem = init.difference(&current).cloned().collect();
            (add, rem)
        });
        if to_add.is_empty() && to_remove.is_empty() {
            on_close.run(());
            return;
        }

        busy.set(true);
        error.set(None);
        let cid = cid_submit.clone();
        let label = name_submit.clone();
        spawn_local(async move {
            let mut latest_groups: Option<Vec<TubeChannelGroup>> = None;
            let mut first_err: Option<String> = None;

            for gid in to_add {
                let req = TubeSubscriptionBulkRequest {
                    action: TubeSubscriptionBulkAction::AddToGroup {
                        group_id: gid.clone(),
                    },
                    channel_ids: vec![cid.clone()],
                };
                match api_post::<_, TubeSubscriptionBulkResult>(
                    &format!("{API}/subscriptions/bulk"),
                    &req,
                )
                .await
                {
                    Ok(res) => {
                        let _ = initial_set.try_update_value(|s| {
                            s.insert(gid);
                        });
                        latest_groups = Some(res.groups);
                    }
                    Err(err) => {
                        first_err = Some(err.message);
                        break;
                    }
                }
            }

            if first_err.is_none() {
                for gid in to_remove {
                    let req = TubeSubscriptionBulkRequest {
                        action: TubeSubscriptionBulkAction::RemoveFromGroup {
                            group_id: gid.clone(),
                        },
                        channel_ids: vec![cid.clone()],
                    };
                    match api_post::<_, TubeSubscriptionBulkResult>(
                        &format!("{API}/subscriptions/bulk"),
                        &req,
                    )
                    .await
                    {
                        Ok(res) => {
                            let _ = initial_set.try_update_value(|s| {
                                s.remove(&gid);
                            });
                            latest_groups = Some(res.groups);
                        }
                        Err(err) => {
                            first_err = Some(err.message);
                            break;
                        }
                    }
                }
            }

            let _ = busy.try_set(false);
            if let Some(gs) = latest_groups {
                let _ = on_groups_updated.try_run(gs);
            }
            if let Some(msg) = first_err {
                let _ = error.try_set(Some(msg));
            } else {
                tube.toast("ok", format!("Updated groups for {label}"));
                let _ = on_close.try_run(());
            }
        });
    };

    let create_on_key = create_group.clone();
    let create_on_click = create_group;
    let unsub_channel = channel.clone();
    let unsub_label = format!("Unsubscribe from {display_name}");

    view! {
        <TubeDialog
            title=format!("Manage {display_name}")
            title_id="mh-tube-subs-chan-groups-title"
            on_close=on_close
        >
            <form class="mh-drawer-form" on:submit=submit>
                <div class="mh-dialog-body">
                    <div class="af-v2-field">
                        <span class="af-v2-label">"Channel groups"</span>
                        {move || {
                            let list = local_groups.get();
                            if list.is_empty() {
                                view! {
                                    <p class="af-v2-hint">
                                        "No groups yet. Create one below to organize this channel."
                                    </p>
                                }
                                    .into_any()
                            } else {
                                view! {
                                    <div
                                        class="mh-tube-subs-dialog-list"
                                        role="group"
                                        aria-label="Channel groups"
                                    >
                                        {list
                                            .into_iter()
                                            .map(|g| {
                                                let id_check = g.id.clone();
                                                let id_toggle = g.id.clone();
                                                view! {
                                                    <label class="mh-menu-item">
                                                        <input
                                                            type="checkbox"
                                                            class="mh-tube-subs-check"
                                                            disabled=move || busy.get() || creating.get()
                                                            prop:checked=move || {
                                                                checked.with(|s| s.contains(&id_check))
                                                            }
                                                            on:change=move |_| {
                                                                checked.update(|s| {
                                                                    if !s.remove(&id_toggle) {
                                                                        s.insert(id_toggle.clone());
                                                                    }
                                                                });
                                                            }
                                                        />
                                                        <span>{g.name}</span>
                                                    </label>
                                                }
                                            })
                                            .collect_view()}
                                    </div>
                                }
                                    .into_any()
                            }
                        }}
                    </div>

                    <div class="af-v2-field">
                        <label class="af-v2-label" for="mh-tube-subs-quick-group">
                            "Create new group"
                        </label>
                        <div class="mh-tube-subs-dialog-inline-create">
                            <input
                                id="mh-tube-subs-quick-group"
                                class="af-v2-input"
                                type="text"
                                placeholder="New group name"
                                maxlength=TUBE_MAX_GROUP_NAME_CHARS.to_string()
                                disabled=move || busy.get() || creating.get()
                                prop:value=move || new_group_name.get()
                                on:input=move |ev| {
                                    new_group_name.set(event_target_value(&ev));
                                    error.set(None);
                                }
                                on:keydown=move |ev: web_sys::KeyboardEvent| {
                                    if ev.key() == "Enter" {
                                        ev.prevent_default();
                                        create_on_key();
                                    }
                                }
                            />
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                disabled=move || {
                                    busy.get()
                                        || creating.get()
                                        || new_group_name.with(|s| s.trim().is_empty())
                                }
                                on:click=move |_| create_on_click()
                            >
                                <Icon name=IconName::Plus class="af-icon--sm" />
                                {move || if creating.get() { "Creating…" } else { "Create" }}
                            </button>
                        </div>
                    </div>

                    {move || {
                        error.get().map(|msg| {
                            view! {
                                <p class="mh-tube-subs-dialog-err" role="alert">{msg}</p>
                            }
                        })
                    }}

                    <div class="mh-tube-subs-dialog-danger-row">
                        <span class="af-v2-hint">"Stop following this channel"</span>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-tone="bad"
                            aria-label=unsub_label
                            disabled=move || busy.get() || creating.get()
                            on:click=move |_| {
                                on_unsubscribe.run(unsub_channel.clone());
                                on_close.run(());
                            }
                        >
                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                            "Unsubscribe"
                        </button>
                    </div>
                </div>
                <div class="mh-dialog-foot">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        disabled=move || busy.get() || creating.get()
                        on:click=move |_| on_close.run(())
                    >
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class="af-v2-btn af-v2-btn--sm af-v2-btn-primary"
                        disabled=move || busy.get() || creating.get()
                    >
                        {move || if busy.get() { "Saving…" } else { "Save" }}
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

#[component]
fn BulkGroupPickDialog(
    mode: BulkGroupMode,
    groups: Vec<(TubeChannelGroup, usize)>,
    selected_ids: Vec<String>,
    on_close: Callback<()>,
    on_applied: Callback<Vec<TubeChannelGroup>>,
    on_new_group_from_selection: Callback<()>,
) -> impl IntoView {
    let tube = tube();
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let count = selected_ids.len();
    let title = match mode {
        BulkGroupMode::Add => format!(
            "Add {} {} to group",
            format_thousands(count),
            plural(count, "channel", "channels")
        ),
        BulkGroupMode::Remove => format!(
            "Remove {} {} from group",
            format_thousands(count),
            plural(count, "channel", "channels")
        ),
    };
    let ids_store = StoredValue::new(selected_ids);

    let apply_group = move |group_id: String, group_name: String| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let action = match mode {
            BulkGroupMode::Add => TubeSubscriptionBulkAction::AddToGroup { group_id },
            BulkGroupMode::Remove => TubeSubscriptionBulkAction::RemoveFromGroup { group_id },
        };
        let req = TubeSubscriptionBulkRequest {
            action,
            channel_ids: ids_store.get_value(),
        };
        spawn_local(async move {
            let res = api_post::<_, TubeSubscriptionBulkResult>(
                &format!("{API}/subscriptions/bulk"),
                &req,
            )
            .await;
            let _ = busy.try_set(false);
            match res {
                Ok(result) => {
                    let _ = on_applied.try_run(result.groups);
                    let toast_msg = match mode {
                        BulkGroupMode::Add if result.affected == 0 => {
                            format!("Selected channels are already in {group_name}")
                        }
                        BulkGroupMode::Add => format!(
                            "Added {} {} to {group_name}",
                            format_thousands(result.affected),
                            plural(result.affected, "channel", "channels")
                        ),
                        BulkGroupMode::Remove if result.affected == 0 => {
                            format!("None of the selected channels were in {group_name}")
                        }
                        BulkGroupMode::Remove => format!(
                            "Removed {} {} from {group_name}",
                            format_thousands(result.affected),
                            plural(result.affected, "channel", "channels")
                        ),
                    };
                    tube.toast("ok", toast_msg);
                    let _ = on_close.try_run(());
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <TubeDialog
            title=title
            title_id="mh-tube-subs-bulk-group-title"
            on_close=on_close
        >
            <div class="mh-dialog-body">
                {if groups.is_empty() {
                    view! {
                        <p class="af-v2-hint">
                            "You don't have any channel groups yet."
                        </p>
                    }
                        .into_any()
                } else {
                    view! {
                        <div class="mh-tube-subs-dialog-list" role="group" aria-label="Groups">
                            {groups
                                .into_iter()
                                .map(|(g, member_count)| {
                                    let gid = g.id.clone();
                                    let gname = g.name.clone();
                                    view! {
                                        <button
                                            type="button"
                                            class="mh-menu-item"
                                            disabled=move || busy.get()
                                            on:click=move |_| {
                                                apply_group(gid.clone(), gname.clone());
                                            }
                                        >
                                            <Icon name=IconName::Tag class="af-icon--sm" />
                                            <span>{g.name}</span>
                                            <span class="af-v2-toolbar-spacer"></span>
                                            <span class="af-v2-hint">
                                                {format_thousands(member_count)}
                                            </span>
                                        </button>
                                    }
                                })
                                .collect_view()}
                        </div>
                    }
                        .into_any()
                }}

                {(mode == BulkGroupMode::Add).then(|| {
                    view! {
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            disabled=move || busy.get()
                            on:click=move |_| on_new_group_from_selection.run(())
                        >
                            <Icon name=IconName::Plus class="af-icon--sm" />
                            "New group from selection…"
                        </button>
                    }
                })}

                {move || {
                    error.get().map(|msg| {
                        view! {
                            <p class="mh-tube-subs-dialog-err" role="alert">{msg}</p>
                        }
                    })
                }}
            </div>
            <div class="mh-dialog-foot">
                <button
                    type="button"
                    class="af-v2-btn af-v2-btn--sm"
                    disabled=move || busy.get()
                    on:click=move |_| on_close.run(())
                >
                    "Cancel"
                </button>
            </div>
        </TubeDialog>
    }
}

#[component]
fn DeleteAllSubscriptionsDialog(
    total: usize,
    group_count: usize,
    on_close: Callback<()>,
    on_deleted: Callback<TubeDeleteAllSubscriptionsResult>,
    on_conflict_refresh: Callback<()>,
) -> impl IntoView {
    let downloaded = RwSignal::new(false);
    let delete_groups = RwSignal::new(false);
    let typed = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let conflict = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    let needs_typed_confirm = total >= DELETE_ALL_TYPED_CONFIRM_THRESHOLD;

    let can_confirm = Memo::new(move |_| {
        if busy.get() || conflict.get() || total == 0 {
            return false;
        }
        if needs_typed_confirm {
            typed.with(|s| confirm_count_matches(s, total))
        } else {
            true
        }
    });

    let submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if !can_confirm.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let del_groups = delete_groups.get_untracked();
        spawn_local(async move {
            let path = format!("{API}/subscriptions?confirm={total}&delete_groups={del_groups}");
            let res = api_delete::<TubeDeleteAllSubscriptionsResult>(&path).await;
            let _ = busy.try_set(false);
            match res {
                Ok(result) => {
                    let _ = on_deleted.try_run(result);
                    let _ = on_close.try_run(());
                }
                Err(err) if err.status == 409 => {
                    let _ = conflict.try_set(true);
                    let _ = error.try_set(Some(
                        "Your subscriptions changed — refreshing the list so you can review the new total."
                            .to_string(),
                    ));
                    let _ = on_conflict_refresh.try_run(());
                }
                Err(err) => {
                    let _ = error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <TubeDialog
            title=format!(
                "Unsubscribe from all {} {}?",
                format_thousands(total),
                plural(total, "channel", "channels")
            )
            title_id="mh-tube-subs-delete-all-title"
            on_close=on_close
        >
            <form class="mh-drawer-form" on:submit=submit>
                <div class="mh-dialog-body">
                    <p>
                        "Your subscriptions feed will be empty. Watch history, playlists, and saved videos aren't affected."
                    </p>

                    <div class="mh-tube-subs-dialog-backup">
                        <div class="mh-tube-subs-dialog-backup-copy">
                            <span class="mh-tube-subs-dialog-backup-title">
                                "Download a backup first"
                            </span>
                            <span class="af-v2-hint">
                                "Export your channels and groups as JSON before clearing."
                            </span>
                        </div>
                        <div class="mh-tube-subs-dialog-backup-actions">
                            <a
                                class="af-v2-btn af-v2-btn--sm"
                                href="/api/hub/tube/export"
                                download="mchub-youtube-export.json"
                                on:click=move |_| downloaded.set(true)
                            >
                                <Icon name=IconName::Download class="af-icon--sm" />
                                "Download backup (JSON)"
                            </a>
                            <Show when=move || downloaded.get()>
                                <span class="mh-tube-subs-dialog-downloaded">
                                    <Icon name=IconName::Check class="af-icon--sm" />
                                    "Downloaded"
                                </span>
                            </Show>
                        </div>
                    </div>

                    {(group_count > 0).then(|| {
                        view! {
                            <label class="mh-tube-subs-dialog-check">
                                <input
                                    type="checkbox"
                                    class="mh-tube-subs-check"
                                    prop:checked=move || delete_groups.get()
                                    disabled=move || busy.get() || conflict.get()
                                    on:change=move |ev| delete_groups.set(input_checked(&ev))
                                />
                                <span>
                                    {format!(
                                        "Also delete my {} channel {}",
                                        format_thousands(group_count),
                                        plural(group_count, "group", "groups")
                                    )}
                                </span>
                            </label>
                        }
                    })}

                    {needs_typed_confirm.then(|| {
                        view! {
                            <label class="af-v2-field">
                                <span class="af-v2-label">
                                    {format!("Type {total} to confirm")}
                                </span>
                                <input
                                    class="af-v2-input"
                                    type="text"
                                    inputmode="numeric"
                                    autocomplete="off"
                                    placeholder=total.to_string()
                                    disabled=move || busy.get() || conflict.get()
                                    prop:value=move || typed.get()
                                    on:input=move |ev| {
                                        typed.set(event_target_value(&ev));
                                        error.set(None);
                                    }
                                />
                            </label>
                        }
                    })}

                    {move || {
                        error.get().map(|msg| {
                            view! {
                                <p class="mh-tube-subs-dialog-err" role="alert">{msg}</p>
                            }
                        })
                    }}
                </div>
                <div class="mh-dialog-foot">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        disabled=move || busy.get()
                        on:click=move |_| on_close.run(())
                    >
                        {move || if conflict.get() { "Close" } else { "Cancel" }}
                    </button>
                    <button
                        type="submit"
                        class="af-v2-btn af-v2-btn--sm"
                        data-tone="bad"
                        disabled=move || !can_confirm.get()
                    >
                        {move || {
                            if busy.get() {
                                "Unsubscribing…".to_string()
                            } else {
                                format!(
                                    "Unsubscribe from {} {}",
                                    format_thousands(total),
                                    plural(total, "channel", "channels")
                                )
                            }
                        }}
                    </button>
                </div>
            </form>
        </TubeDialog>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_thousands_with_commas() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(42), "42");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1_000), "1,000");
        assert_eq!(format_thousands(2_000), "2,000");
        assert_eq!(format_thousands(12_345), "12,345");
        assert_eq!(format_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn pluralizes_counts() {
        assert_eq!(plural(0, "channel", "channels"), "channels");
        assert_eq!(plural(1, "channel", "channels"), "channel");
        assert_eq!(plural(2, "channel", "channels"), "channels");
    }

    #[test]
    fn typed_confirm_accepts_plain_or_comma_formatted_numbers() {
        assert!(confirm_count_matches("1842", 1842));
        assert!(confirm_count_matches("1,842", 1842));
        assert!(confirm_count_matches(" 1,842 ", 1842));
        assert!(!confirm_count_matches("184", 1842));
        assert!(!confirm_count_matches("", 0));
    }
}
