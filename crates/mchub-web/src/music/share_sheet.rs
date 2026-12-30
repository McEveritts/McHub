//! "Share to Chat" step for Music: asks which chat channel gets the song, album, or playlist.
//!
//! Mounted once inside `<MusicPlayerHost/>`; anything that shares from Music sets
//! `app.music_share`.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{ChannelSummary, ChannelsResponse, MUSIC_CHANNEL};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_get, encode_uri_component};
use crate::icons::{Icon, IconName};
use crate::music::components::{
    close_music_sheet_history, navigate_from_music_sheet_with_action, open_music_sheet_history,
};
use crate::music::credits::{
    active_html_element, focus_first_in, restore_focus, trap_dialog_focus,
};
use crate::music::ui::{MusicLoading, MusicLoadingKind};
use crate::pages::discuss::{channel_icon, channel_label};
use crate::{AppContext, PendingDiscussDraft};

/// Channels a message can go to: Music first, then the order Chat shows them.
fn open_channels(mut channels: Vec<ChannelSummary>) -> Vec<ChannelSummary> {
    channels.retain(|c| c.archived_at.is_none());
    channels.sort_by_key(|c| (c.slug != MUSIC_CHANNEL.0, c.sort_order));
    channels
}

/// Opens Chat in `channel` with the shared card in the message box.
fn open_chat(app: AppContext, draft: PendingDiscussDraft, channel: String) {
    let href = format!("/discuss?channel={}", encode_uri_component(&channel));
    let draft = PendingDiscussDraft { channel, ..draft };
    navigate_from_music_sheet_with_action(
        &app,
        &href,
        Some(Box::new(move || app.discuss_draft.set(Some(draft)))),
    );
}

#[component]
pub fn MusicShareSheet() -> impl IntoView {
    let app = crate::app();
    let channels = RwSignal::new(None::<Vec<ChannelSummary>>);
    let dialog_ref = NodeRef::<leptos::html::Div>::new();
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let sheet_history_id = StoredValue::new(None::<u64>);
    let backdrop_pressed = StoredValue::new(false);
    let open_seq = StoredValue::new(0u64);
    let open = Memo::new(move |_| app.music_share.with(Option::is_some));
    let close = move || app.music_share.set(None);

    Effect::new(move |was_open: Option<bool>| {
        let is_open = open.get();
        let was_open = was_open.unwrap_or(false);
        if is_open && !was_open {
            let seq = open_seq
                .try_update_value(|n| {
                    *n = n.wrapping_add(1);
                    *n
                })
                .unwrap_or(1);
            let id = open_music_sheet_history(move |navigating_away| {
                let _ = sheet_history_id.try_set_value(None);
                if navigating_away {
                    let _ = trigger_el.try_set_value(None);
                }
                let _ = app.music_share.try_set(None);
            });
            let _ = sheet_history_id.try_set_value(id);
            trigger_el.set_value(active_html_element());
            channels.set(None);
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open_seq.try_get_value() == Some(seq) {
                    if let Some(el) = dialog_ref.try_get_untracked().flatten() {
                        focus_first_in(el.as_ref());
                    }
                }
            });
            spawn_local(async move {
                let res = api_get::<ChannelsResponse>("/api/hub/chat/channels").await;
                if open_seq.try_get_value() != Some(seq) {
                    return;
                }
                let Some(Some(draft)) = app.music_share.try_get_untracked() else {
                    return;
                };
                let list = res.map(|r| open_channels(r.channels)).unwrap_or_default();
                match list.as_slice() {
                    // Chat shows its own message when it cannot load either.
                    [] => {
                        let channel = draft.channel.clone();
                        open_chat(app, draft, channel);
                    }
                    [only] => open_chat(app, draft, only.slug.clone()),
                    _ => {
                        let _ = channels.try_set(Some(list));
                    }
                }
            });
        } else if !is_open && was_open {
            let _ = open_seq.try_update_value(|n| *n = n.wrapping_add(1));
            if let Some(id) = sheet_history_id.try_get_value().flatten() {
                let _ = sheet_history_id.try_set_value(None);
                close_music_sheet_history(id);
            }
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
                    aria-labelledby="mu-share-title"
                    aria-describedby="mu-share-subtitle"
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
                            <h2 id="mu-share-title" class="mu-sheet-title">"Share to Chat"</h2>
                            <p id="mu-share-subtitle" class="mu-playlist-picker-sub">
                                {move || app.music_share.with(|d| {
                                    d.as_ref().map(|d| d.media_ref.title.clone()).unwrap_or_default()
                                })}
                            </p>
                        </div>
                        <button
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Share to Chat"
                            on:click=move |_| close()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </header>
                    <div class="mu-sheet-body">
                        {move || match channels.get() {
                            None => view! { <MusicLoading kind=MusicLoadingKind::Rows /> }.into_any(),
                            Some(list) => view! {
                                <ul class="mu-playlist-picker-list">
                                    {list.into_iter().map(|c| {
                                        let slug = c.slug.clone();
                                        view! {
                                            <li>
                                                <button
                                                    type="button"
                                                    class="mu-playlist-picker-row"
                                                    on:click=move |_| {
                                                        if let Some(draft) = app.music_share.get_untracked() {
                                                            open_chat(app, draft, slug.clone());
                                                        }
                                                    }
                                                >
                                                    <span class="mu-playlist-new-icon" aria-hidden="true">
                                                        <Icon name=channel_icon(&c.icon) class="af-icon--sm" />
                                                    </span>
                                                    <span class="mu-playlist-picker-copy">
                                                        <span class="mu-playlist-picker-name">
                                                            {channel_label(&c.slug, &c.name)}
                                                        </span>
                                                        {(!c.description.trim().is_empty()).then(|| view! {
                                                            <span class="mu-playlist-picker-sub mu-share-about">
                                                                {c.description.clone()}
                                                            </span>
                                                        })}
                                                    </span>
                                                    <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                                </button>
                                            </li>
                                        }
                                    }).collect_view()}
                                </ul>
                            }.into_any(),
                        }}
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
    fn music_comes_first_and_the_rest_keeps_chat_order_without_archived_channels() {
        let channel = |slug: &str, order: i32, archived: bool| ChannelSummary {
            slug: slug.into(),
            name: slug.into(),
            description: String::new(),
            icon: String::new(),
            sort_order: order,
            message_count: 0,
            thread_count: 0,
            last_message_at: None,
            unread_count: 0,
            last_read_message_id: None,
            archived_at: archived.then(|| "2026-12-01T00:00:00Z".to_string()),
            created_by: None,
        };
        let list = open_channels(vec![
            channel("movies", 3, false),
            channel("music", 4, false),
            channel("old", 1, true),
            channel("tv", 2, false),
        ]);
        let slugs: Vec<_> = list.iter().map(|c| c.slug.as_str()).collect();
        assert_eq!(slugs, ["music", "tv", "movies"]);
    }
}
