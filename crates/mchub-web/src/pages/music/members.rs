//! Collaborative playlist member & invite manager (`PlaylistMembersDialog`).
//!
//! Designed to be mounted from
//! `/music/playlist/{id}` (`pages/music/playlist.rs`) and `/music/friends`.
//!
//! # Mount Seam for Playlist Detail (`pages/music/playlist.rs`)
//! ```ignore
//! <crate::pages::music::members::PlaylistMembersDialog
//!     playlist_id=pl_id
//!     playlist_title=pl_title
//!     open=members_open
//!     on_changed=Callback::new(move |_| reload.update(|v| *v += 1))
//! />
//! ```

use leptos::prelude::*;
use mchub_models::{MusicPlaylistInviteResponse, MusicPlaylistMember};
use serde::Serialize;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_patch, api_post, copy_to_clipboard, encode_uri_component,
    fmt_relative_time, focus_by_id,
};
use crate::components::{Avatar, Callout};
use crate::dialog::trap_tab_in_id;
use crate::icons::{Icon, IconName};
use crate::music::social::build_music_share_media_ref;
use crate::music::state::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind};

const MEMBERS_DIALOG_ID: &str = "mu-playlist-members-dialog";
const MEMBERS_CLOSE_BTN_ID: &str = "mu-playlist-members-close";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InviteExpiryChoice {
    Hours24,
    Days7,
    Days30,
    Never,
}

impl InviteExpiryChoice {
    fn from_value(raw: &str) -> Self {
        match raw {
            "24h" => Self::Hours24,
            "30d" => Self::Days30,
            "never" => Self::Never,
            _ => Self::Days7,
        }
    }

    fn as_value(self) -> &'static str {
        match self {
            Self::Hours24 => "24h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::Never => "never",
        }
    }

    fn to_payload(self, rotate: bool) -> InviteCreateBody {
        match self {
            Self::Hours24 => InviteCreateBody {
                rotate,
                expires_in_hours: Some(24),
                never_expires: false,
            },
            Self::Days7 => InviteCreateBody {
                rotate,
                expires_in_hours: Some(168),
                never_expires: false,
            },
            Self::Days30 => InviteCreateBody {
                rotate,
                expires_in_hours: Some(720),
                never_expires: false,
            },
            Self::Never => InviteCreateBody {
                rotate,
                expires_in_hours: None,
                never_expires: true,
            },
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct InviteCreateBody {
    rotate: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_in_hours: Option<u32>,
    never_expires: bool,
}

#[derive(Clone, Debug, Serialize)]
struct UpdateRoleBody {
    role: String,
}

/// Human-friendly label for a playlist collaborator role.
pub fn playlist_role_label(role: &str) -> &'static str {
    match role.trim().to_ascii_lowercase().as_str() {
        "owner" => "Owner",
        "editor" => "Editor",
        "viewer" => "Viewer",
        _ => "Member",
    }
}

/// Builds a full absolute join URL when running in a browser, falling back to `join_path`.
pub fn format_full_join_url(origin: Option<&str>, join_path: &str) -> String {
    let clean_path = if join_path.starts_with('/') {
        join_path.to_string()
    } else {
        format!("/{join_path}")
    };
    match origin.map(str::trim).filter(|o| !o.is_empty()) {
        Some(base) => format!("{}{clean_path}", base.trim_end_matches('/')),
        None => clean_path,
    }
}

fn current_browser_origin() -> Option<String> {
    web_sys::window().and_then(|w| w.location().origin().ok())
}

fn active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

fn format_invite_expiry_badge(expires_at: Option<&str>) -> String {
    match expires_at.map(str::trim).filter(|s| !s.is_empty()) {
        None => "Never expires".to_string(),
        Some(iso) => {
            if let Some(date_only) = iso.split('T').next().filter(|d| d.len() == 10) {
                format!("Expires {date_only}")
            } else {
                "Expires soon".to_string()
            }
        }
    }
}

/// Accessible collaborative playlist members & invite link dialog.
///
/// - **Owner** can create, copy, share to Chat, rotate, and revoke invite links (with expiry),
///   change members between `editor` and `viewer`, and remove members.
/// - **Editors / Viewers** see all members with roles and can leave the playlist cleanly.
/// - Automatically refreshes live when `WsServerEvent::MusicPlaylistChanged` arrives for this
///   playlist.
#[component]
pub fn PlaylistMembersDialog(
    #[prop(into)] playlist_id: Signal<String>,
    #[prop(into)] playlist_title: Signal<String>,
    open: RwSignal<bool>,
    #[prop(optional)] on_changed: Option<Callback<()>>,
) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();

    let members = RwSignal::new(None::<Result<Vec<MusicPlaylistMember>, String>>);
    let invite = RwSignal::new(None::<MusicPlaylistInviteResponse>);
    let invite_error = RwSignal::new(None::<String>);
    let expiry_choice = RwSignal::new(InviteExpiryChoice::Days7);
    let copied = RwSignal::new(false);
    let action_busy = RwSignal::new(false);
    let role_busy_uid = RwSignal::new(None::<String>);
    let confirm_remove_uid = RwSignal::new(None::<String>);
    let confirm_leave = RwSignal::new(false);
    let reload = RwSignal::new(0u64);
    let trigger_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let focus_timer = StoredValue::new_local(None::<gloo_timers::callback::Timeout>);

    let my_user_id = Memo::new(move |_| {
        app.session
            .with(|s| s.as_ref().map(|sess| sess.user.id.clone()))
    });

    let my_role = Memo::new(move |_| {
        let me = my_user_id.get()?;
        members.with(|m| {
            m.as_ref()
                .and_then(|res| res.as_ref().ok())
                .and_then(|list| list.iter().find(|item| item.user.id == me))
                .map(|item| item.role.clone())
        })
    });

    let is_owner = Memo::new(move |_| my_role.get().as_deref() == Some("owner"));

    // React to live MusicPlaylistChanged WS events matching this playlist while dialog is open.
    let matching_ws_rev = Memo::new(move |_| {
        let pid = playlist_id.get();
        music.and_then(|m| {
            m.playlist_revision
                .with(|rev| rev.as_ref().filter(|(id, _)| *id == pid).map(|(_, r)| *r))
        })
    });

    let close_dialog = move || {
        open.set(false);
        confirm_remove_uid.set(None);
        confirm_leave.set(false);
        copied.set(false);
    };

    // Focus management on open/close.
    Effect::new(move |was_open: Option<bool>| {
        let is_open = open.get();
        if is_open && was_open != Some(true) {
            let _ = trigger_el.try_set_value(active_html_element());
            let timer = gloo_timers::callback::Timeout::new(30, move || {
                focus_by_id(MEMBERS_CLOSE_BTN_ID);
            });
            let _ = focus_timer.try_set_value(Some(timer));
        } else if !is_open && was_open == Some(true) {
            let _ = focus_timer.try_set_value(None);
            if let Some(Some(el)) = trigger_el.try_get_value() {
                if el.is_connected() {
                    let _ = el.focus();
                }
            }
            let _ = trigger_el.try_set_value(None);
        }
        is_open
    });

    // Global Escape listener while open.
    let esc_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() == "Escape" && open.try_get_untracked().unwrap_or(false) {
            ev.prevent_default();
            close_dialog();
        }
    });
    on_cleanup(move || {
        esc_handle.remove();
        let _ = focus_timer.try_set_value(None);
    });

    // Fetch members (and owner invite state) whenever dialog opens, playlist changes, or WS bumps.
    Effect::new(move |_| {
        if !open.get() {
            return;
        }
        let pid = playlist_id.get();
        reload.track();
        matching_ws_rev.track();
        if pid.trim().is_empty() {
            return;
        }
        let me = my_user_id.get_untracked();
        invite_error.set(None);
        spawn_local(async move {
            let members_url = format!(
                "/api/hub/music/playlists/{}/members",
                encode_uri_component(&pid)
            );
            match api_get::<Vec<MusicPlaylistMember>>(&members_url).await {
                Ok(list) => {
                    let am_owner = me.as_deref().is_some_and(|uid| {
                        list.iter()
                            .any(|m| m.user.id == uid && m.role.eq_ignore_ascii_case("owner"))
                    });
                    let _ = members.try_set(Some(Ok(list)));
                    if am_owner {
                        let inv_url = format!(
                            "/api/hub/music/playlists/{}/invite",
                            encode_uri_component(&pid)
                        );
                        match api_get::<MusicPlaylistInviteResponse>(&inv_url).await {
                            Ok(inv) => {
                                let _ = invite.try_set(Some(inv));
                                let _ = invite_error.try_set(None);
                            }
                            Err(err) if err.status == 404 => {
                                let _ = invite.try_set(None);
                                let _ = invite_error.try_set(None);
                            }
                            Err(err) => {
                                let _ = invite_error.try_set(Some(err.message));
                            }
                        }
                    } else {
                        let _ = invite.try_set(None);
                    }
                }
                Err(err) => {
                    let _ = members.try_set(Some(Err(err.message)));
                }
            }
        });
    });

    let create_or_rotate_invite = move |rotate: bool| {
        let pid = playlist_id.get_untracked();
        if pid.trim().is_empty() || action_busy.get_untracked() {
            return;
        }
        let body = expiry_choice.get_untracked().to_payload(rotate);
        action_busy.set(true);
        invite_error.set(None);
        copied.set(false);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/{}/invite",
                encode_uri_component(&pid)
            );
            let res = api_post::<InviteCreateBody, MusicPlaylistInviteResponse>(&url, &body).await;
            let _ = action_busy.try_set(false);
            match res {
                Ok(inv) => {
                    let _ = invite.try_set(Some(inv));
                    if let Some(cb) = on_changed {
                        let _ = cb.try_run(());
                    }
                    app.show_toast(
                        "ok",
                        if rotate {
                            "Invite link rotated. Old links no longer work."
                        } else {
                            "Collaborative invite link created."
                        },
                    );
                }
                Err(err) => {
                    let _ = invite_error.try_set(Some(err.message.clone()));
                    app.show_toast("bad", &err.message);
                }
            }
        });
    };

    let revoke_invite = move |_| {
        let pid = playlist_id.get_untracked();
        if pid.trim().is_empty() || action_busy.get_untracked() {
            return;
        }
        action_busy.set(true);
        invite_error.set(None);
        copied.set(false);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/{}/invite",
                encode_uri_component(&pid)
            );
            let res = api_delete::<serde_json::Value>(&url).await;
            let _ = action_busy.try_set(false);
            match res {
                Ok(_) => {
                    let _ = invite.try_set(None);
                    if let Some(cb) = on_changed {
                        let _ = cb.try_run(());
                    }
                    app.show_toast("ok", "Invite link revoked.");
                }
                Err(err) => {
                    let _ = invite_error.try_set(Some(err.message.clone()));
                    app.show_toast("bad", &err.message);
                }
            }
        });
    };

    let leave_playlist = move |_| {
        let pid = playlist_id.get_untracked();
        let Some(me) = my_user_id.get_untracked() else {
            return;
        };
        if pid.trim().is_empty() || action_busy.get_untracked() {
            return;
        }
        action_busy.set(true);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/{}/members/{}",
                encode_uri_component(&pid),
                encode_uri_component(&me)
            );
            let res = api_delete::<serde_json::Value>(&url).await;
            let _ = action_busy.try_set(false);
            match res {
                Ok(_) => {
                    let _ = confirm_leave.try_set(false);
                    let _ = open.try_set(false);
                    if let Some(cb) = on_changed {
                        let _ = cb.try_run(());
                    }
                    app.show_toast("ok", "You left the playlist.");
                    let cur_path = app.path.get_untracked();
                    if cur_path.contains(&format!("/music/playlist/{pid}")) {
                        app.navigate("/music/library/playlists");
                    }
                }
                Err(err) => app.show_toast("bad", &err.message),
            }
        });
    };

    view! {
        <Show when=move || open.get()>
            <div
                class="mh-backdrop mu-members-backdrop"
                on:click=move |_| close_dialog()
            >
                <div
                    id=MEMBERS_DIALOG_ID
                    class="mh-modal mu-dlg mu-members-modal"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="mu-members-dialog-title"
                    tabindex="-1"
                    on:click=move |ev| ev.stop_propagation()
                    on:keydown=move |ev| {
                        if ev.key() == "Escape" {
                            ev.prevent_default();
                            close_dialog();
                        } else {
                            trap_tab_in_id(&ev, MEMBERS_DIALOG_ID);
                        }
                    }
                >
                    <header class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="mu-members-dialog-title" class="mh-dialog-title">
                                {move || if is_owner.get() { "Members & Invite" } else { "Members" }}
                            </h2>
                            <p class="mh-dialog-sub">
                                {move || {
                                    let t = playlist_title.get();
                                    let count = members.with(|m| {
                                        m.as_ref()
                                            .and_then(|r| r.as_ref().ok())
                                            .map(Vec::len)
                                    });
                                    match count {
                                        Some(n) => format!(
                                            "{t} · {n} {}",
                                            if n == 1 { "member" } else { "members" }
                                        ),
                                        None => t,
                                    }
                                }}
                            </p>
                        </div>
                        <button
                            id=MEMBERS_CLOSE_BTN_ID
                            type="button"
                            class="af-v2-icon-btn mu-touch-btn"
                            data-variant="ghost"
                            aria-label="Close members dialog"
                            on:click=move |_| close_dialog()
                        >
                            <Icon name=IconName::X class="af-icon--sm" />
                        </button>
                    </header>

                    <div class="mh-dialog-body">
                        {move || {
                            let owner = members.with(|m| {
                                m.as_ref()
                                    .and_then(|r| r.as_ref().ok())
                                    .and_then(|list| list.iter().find(|item| item.role == "owner"))
                                    .map(|item| item.user.display_name.clone())
                            });
                            owner.filter(|_| !is_owner.get()).map(|name| view! {
                                <p class="mu-members-note">{format!("Only {name} can invite people.")}</p>
                            })
                        }}
                        <Show when=move || is_owner.get()>
                            <section class="mu-members-invite-box" aria-label="Playlist invite link">
                                <div class="mu-members-section-head">
                                    <div class="mu-members-section-title-row">
                                        <h3 class="mu-members-section-title">"Invite Link"</h3>
                                    </div>
                                    <label class="mu-expiry-field">
                                        <span class="mu-expiry-label">"Expiry"</span>
                                        <select
                                            class="af-v2-select mu-invite-expiry"
                                            aria-label="Invite link expiry"
                                            prop:value=move || expiry_choice.get().as_value()
                                            on:change=move |ev| {
                                                expiry_choice.set(InviteExpiryChoice::from_value(
                                                    &event_target_value(&ev),
                                                ));
                                            }
                                        >
                                            <option value="24h">"24 hours"</option>
                                            <option value="7d">"7 days"</option>
                                            <option value="30d">"30 days"</option>
                                            <option value="never">"Never"</option>
                                        </select>
                                    </label>
                                </div>

                                {move || invite_error.get().map(|err| view! {
                                    <Callout tone="bad" title="Invite link error" body=err />
                                })}

                                {move || match invite.get() {
                                    Some(inv) => {
                                        let full_url = format_full_join_url(
                                            current_browser_origin().as_deref(),
                                            &inv.join_path,
                                        );
                                        let url_title = full_url.clone();
                                        let url_copy = full_url.clone();
                                        let code_display = inv.invite_code.clone();
                                        let exp_label = format_invite_expiry_badge(
                                            inv.expires_at.as_deref(),
                                        );
                                        let join_path_share = inv.join_path.clone();

                                        view! {
                                            <div class="mu-invite-active">
                                                <div class="mu-invite-code-row">
                                                    <span class="mu-code-badge">{code_display}</span>
                                                    <span class="mu-member-meta">{exp_label}</span>
                                                </div>
                                                <div class="mu-invite-url-well" title=url_title>
                                                    <span class="mu-invite-url-text">{full_url}</span>
                                                </div>
                                                <div class="mu-invite-actions">
                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        data-tone="accent"
                                                        on:click=move |_| {
                                                            let text = url_copy.clone();
                                                            spawn_local(async move {
                                                                if copy_to_clipboard(&text).await {
                                                                    let _ = copied.try_set(true);
                                                                    app.show_toast("ok", "Invite link copied.");
                                                                } else {
                                                                    app.show_toast("warn", "Could not access clipboard.");
                                                                }
                                                            });
                                                        }
                                                    >
                                                        {move || {
                                                            if copied.get() {
                                                                view! { <Icon name=IconName::Check class="af-icon--sm" /> }.into_any()
                                                            } else {
                                                                view! { <Icon name=IconName::Copy class="af-icon--sm" /> }.into_any()
                                                            }
                                                        }}
                                                        <span>{move || if copied.get() { "Copied" } else { "Copy Link" }}</span>
                                                    </button>

                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        on:click=move |_| {
                                                            let pid = playlist_id.get_untracked();
                                                            let title = playlist_title.get_untracked();
                                                            if let Some(mref) = build_music_share_media_ref(
                                                                "playlist",
                                                                &pid,
                                                                &title,
                                                                Some("Collaborative playlist".to_string()),
                                                                None,
                                                            ) {
                                                                let body = format!(
                                                                    "Join collaborative playlist \"{title}\": {}",
                                                                    format_full_join_url(
                                                                        current_browser_origin().as_deref(),
                                                                        &join_path_share,
                                                                    )
                                                                );
                                                                close_dialog();
                                                                app.open_discuss_with_media_ref_and_body(
                                                                    mref,
                                                                    Some(body),
                                                                );
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::Share2 class="af-icon--sm" />
                                                        <span>"Share to Chat"</span>
                                                    </button>

                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        data-variant="ghost"
                                                        disabled=move || action_busy.get()
                                                        on:click=move |_| create_or_rotate_invite(true)
                                                    >
                                                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                        <span>"Rotate"</span>
                                                    </button>

                                                    <button
                                                        type="button"
                                                        class="af-v2-btn"
                                                        data-variant="ghost"
                                                        data-tone="bad"
                                                        disabled=move || action_busy.get()
                                                        on:click=revoke_invite
                                                    >
                                                        <Icon name=IconName::Unlink class="af-icon--sm" />
                                                        <span>"Revoke"</span>
                                                    </button>
                                                </div>
                                                <p class="mu-invite-hint">
                                                    "Removing a member, making one a viewer, or turning collaboration off ends this invite link. Turning it off also removes everyone else."
                                                </p>
                                            </div>
                                        }
                                        .into_any()
                                    }
                                    None => view! {
                                        <div class="mu-invite-empty">
                                            <p class="mu-invite-hint">
                                                "Create an invite link so household members can join and add songs together. Existing members keep access even if you revoke the link."
                                            </p>
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                data-tone="accent"
                                                disabled=move || action_busy.get()
                                                on:click=move |_| create_or_rotate_invite(false)
                                            >
                                                <Icon name=IconName::UserPlus class="af-icon--sm" />
                                                <span>"Create Invite Link"</span>
                                            </button>
                                        </div>
                                    }
                                    .into_any(),
                                }}
                            </section>
                        </Show>

                        <section class="mu-members-list-section" aria-label="Playlist members">
                            <div class="mu-members-section-head">
                                <div class="mu-members-section-title-row">
                                    <h3 class="mu-members-section-title">"People"</h3>
                                </div>
                            </div>

                            {move || match members.get() {
                                None => view! { <MusicLoading kind=MusicLoadingKind::People /> }.into_any(),
                                Some(Err(msg)) => view! {
                                    <Callout tone="bad" title="Could not load members" body=msg>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            on:click=move |_| reload.update(|v| *v += 1)
                                        >
                                            "Retry"
                                        </button>
                                    </Callout>
                                }
                                .into_any(),
                                Some(Ok(list)) => {
                                    let me = my_user_id.get();
                                    let viewer_owner = is_owner.get();
                                    view! {
                                        <ul class="mu-members-list">
                                            {list
                                                .into_iter()
                                                .map(|member| {
                                                    let uid = member.user.id.clone();
                                                    let uid_role = uid.clone();
                                                    let uid_rem_check = uid.clone();
                                                    let uid_rem_open = uid.clone();
                                                    let uid_rem_exec = uid.clone();
                                                    let uid_busy = uid.clone();
                                                    let is_me = me.as_deref() == Some(uid.as_str());
                                                    let is_row_owner =
                                                        member.role.eq_ignore_ascii_case("owner");
                                                    let joined = fmt_relative_time(&member.joined_at);
                                                    let display_name = member.user.display_name.clone();
                                                    let handle = format!("@{}", member.user.username);
                                                    let role_str = member.role.clone();
                                                    let role_label = playlist_role_label(&role_str);
                                                    let aria_role = format!("Role for {display_name}");
                                                    let aria_remove = format!("Remove {display_name}");

                                                    view! {
                                                        <li class="mu-member-row">
                                                            <Avatar user=member.user.clone() size="sm" />
                                                            <div class="mu-member-copy">
                                                                <div class="mu-member-name-row">
                                                                    <span class="mu-member-name">{display_name}</span>
                                                                    {is_me.then(|| view! {
                                                                        <span class="mu-member-role">"You"</span>
                                                                    })}
                                                                </div>
                                                                <span class="mu-member-meta">
                                                                    {format!("{handle} · joined {joined}")}
                                                                </span>
                                                            </div>

                                                            <div class="mu-member-controls">
                                                                {if is_row_owner {
                                                                    view! {
                                                                        <span class="mu-member-role">"Owner"</span>
                                                                    }
                                                                    .into_any()
                                                                } else if viewer_owner {
                                                                    view! {
                                                                        <>
                                                                            <select
                                                                                class="af-v2-select mu-member-role-select"
                                                                                aria-label=aria_role
                                                                                disabled=move || {
                                                                                    role_busy_uid.with(|b| b.as_deref() == Some(uid_busy.as_str()))
                                                                                }
                                                                                prop:value=role_str.clone()
                                                                                on:change=move |ev| {
                                                                                    let next_role = event_target_value(&ev);
                                                                                    let pid = playlist_id.get_untracked();
                                                                                    let target = uid_role.clone();
                                                                                    role_busy_uid.set(Some(target.clone()));
                                                                                    spawn_local(async move {
                                                                                        let url = format!(
                                                                                            "/api/hub/music/playlists/{}/members/{}",
                                                                                            encode_uri_component(&pid),
                                                                                            encode_uri_component(&target),
                                                                                        );
                                                                                        let res = api_patch::<UpdateRoleBody, MusicPlaylistMember>(
                                                                                            &url,
                                                                                            &UpdateRoleBody { role: next_role.clone() },
                                                                                        )
                                                                                        .await;
                                                                                        let _ = role_busy_uid.try_set(None);
                                                                                        match res {
                                                                                            Ok(updated) => {
                                                                                                let demoted_to_viewer = updated.role.eq_ignore_ascii_case("viewer");
                                                                                                let _ = members.try_update(|slot| {
                                                                                                    if let Some(Ok(list)) = slot {
                                                                                                        if let Some(row) = list.iter_mut().find(|m| m.user.id == updated.user.id) {
                                                                                                            row.role = updated.role.clone();
                                                                                                        }
                                                                                                    }
                                                                                                });
                                                                                                if demoted_to_viewer {
                                                                                                    let _ = invite.try_set(None);
                                                                                                    let _ = reload.try_update(|v| *v += 1);
                                                                                                }
                                                                                                if let Some(cb) = on_changed {
                                                                                                    let _ = cb.try_run(());
                                                                                                }
                                                                                                app.show_toast(
                                                                                                    "ok",
                                                                                                    if demoted_to_viewer {
                                                                                                        format!(
                                                                                                            "Updated {} to Viewer. The old invite link no longer works.",
                                                                                                            updated.user.display_name,
                                                                                                        )
                                                                                                    } else {
                                                                                                        format!(
                                                                                                            "Updated {} to {}.",
                                                                                                            updated.user.display_name,
                                                                                                            playlist_role_label(&updated.role)
                                                                                                        )
                                                                                                    },
                                                                                                );
                                                                                            }
                                                                                            Err(err) => {
                                                                                                app.show_toast("bad", &err.message);
                                                                                                let _ = reload.try_update(|v| *v += 1);
                                                                                            }
                                                                                        }
                                                                                    });
                                                                                }
                                                                            >
                                                                                <option value="editor">"Editor"</option>
                                                                                <option value="viewer">"Viewer"</option>
                                                                            </select>

                                                                            {move || {
                                                                                let confirming = confirm_remove_uid.with(|c| {
                                                                                    c.as_deref() == Some(uid_rem_check.as_str())
                                                                                });
                                                                                if confirming {
                                                                                    let exec_uid = uid_rem_exec.clone();
                                                                                    view! {
                                                                                        <div class="mu-member-confirm">
                                                                                            <button
                                                                                                type="button"
                                                                                                class="af-v2-btn"
                                                                                                data-tone="bad"
                                                                                                disabled=move || action_busy.get()
                                                                                                on:click=move |_| {
                                                                                                    let pid = playlist_id.get_untracked();
                                                                                                    let target = exec_uid.clone();
                                                                                                    action_busy.set(true);
                                                                                                    spawn_local(async move {
                                                                                                        let url = format!(
                                                                                                            "/api/hub/music/playlists/{}/members/{}",
                                                                                                            encode_uri_component(&pid),
                                                                                                            encode_uri_component(&target),
                                                                                                        );
                                                                                                        let res = api_delete::<serde_json::Value>(&url).await;
                                                                                                        let _ = action_busy.try_set(false);
                                                                                                        let _ = confirm_remove_uid.try_set(None);
                                                                                                        match res {
                                                                                                            Ok(_) => {
                                                                                                                let _ = members.try_update(|slot| {
                                                                                                                    if let Some(Ok(list)) = slot {
                                                                                                                        list.retain(|m| m.user.id != target);
                                                                                                                    }
                                                                                                                });
                                                                                                                let _ = invite.try_set(None);
                                                                                                                let _ = reload.try_update(|v| *v += 1);
                                                                                                                if let Some(cb) = on_changed {
                                                                                                                    let _ = cb.try_run(());
                                                                                                                }
                                                                                                                app.show_toast(
                                                                                                                    "ok",
                                                                                                                    "Member removed. The old invite link no longer works.",
                                                                                                                );
                                                                                                            }
                                                                                                            Err(err) => app.show_toast("bad", &err.message),
                                                                                                        }
                                                                                                    });
                                                                                                }
                                                                                            >
                                                                                                "Remove"
                                                                                            </button>
                                                                                            <button
                                                                                                type="button"
                                                                                                class="af-v2-btn"
                                                                                                data-variant="ghost"
                                                                                                on:click=move |_| confirm_remove_uid.set(None)
                                                                                            >
                                                                                                "Cancel"
                                                                                            </button>
                                                                                        </div>
                                                                                    }
                                                                                    .into_any()
                                                                                } else {
                                                                                    let open_uid = uid_rem_open.clone();
                                                                                    view! {
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-icon-btn mu-touch-btn"
                                                                                            data-variant="ghost"
                                                                                            aria-label=aria_remove.clone()
                                                                                            on:click=move |_| confirm_remove_uid.set(Some(open_uid.clone()))
                                                                                        >
                                                                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                                        </button>
                                                                                    }
                                                                                    .into_any()
                                                                                }
                                                                            }}
                                                                        </>
                                                                    }
                                                                    .into_any()
                                                                } else {
                                                                    view! {
                                                                        <span class="mu-member-role">{role_label}</span>
                                                                    }
                                                                    .into_any()
                                                                }}
                                                            </div>
                                                        </li>
                                                    }
                                                })
                                                .collect_view()}
                                        </ul>
                                    }
                                    .into_any()
                                }
                            }}
                        </section>
                    </div>

                    <footer class="mh-dialog-foot mu-members-foot">
                        <div class="mu-members-foot-left">
                            {move || {
                                let can_leave = matches!(
                                    my_role.get().as_deref(),
                                    Some("editor") | Some("viewer")
                                );
                                can_leave.then(|| {
                                    if confirm_leave.get() {
                                        view! {
                                            <div class="mu-member-confirm">
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    data-tone="bad"
                                                    disabled=move || action_busy.get()
                                                    on:click=leave_playlist
                                                >
                                                    "Confirm Leave"
                                                </button>
                                                <button
                                                    type="button"
                                                    class="af-v2-btn"
                                                    data-variant="ghost"
                                                    on:click=move |_| confirm_leave.set(false)
                                                >
                                                    "Cancel"
                                                </button>
                                            </div>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <button
                                                type="button"
                                                class="af-v2-btn"
                                                data-variant="ghost"
                                                data-tone="bad"
                                                on:click=move |_| confirm_leave.set(true)
                                            >
                                                <Icon name=IconName::LogOut class="af-icon--sm" />
                                                <span>"Leave Playlist"</span>
                                            </button>
                                        }
                                        .into_any()
                                    }
                                })
                            }}
                        </div>
                        <button
                            type="button"
                            class="af-v2-btn"
                            on:click=move |_| close_dialog()
                        >
                            "Done"
                        </button>
                    </footer>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_labels_and_join_urls_format_cleanly() {
        assert_eq!(playlist_role_label("owner"), "Owner");
        assert_eq!(playlist_role_label("EDITOR"), "Editor");
        assert_eq!(playlist_role_label("viewer"), "Viewer");
        assert_eq!(playlist_role_label("custom"), "Member");

        assert_eq!(
            format_full_join_url(Some("http://127.0.0.1:8470/"), "/music/join/ROAD26"),
            "http://127.0.0.1:8470/music/join/ROAD26"
        );
        assert_eq!(
            format_full_join_url(Some("https://mchub.local"), "music/join/ABCD12"),
            "https://mchub.local/music/join/ABCD12"
        );
        assert_eq!(
            format_full_join_url(None, "/music/join/ROAD26"),
            "/music/join/ROAD26"
        );
    }

    #[test]
    fn expiry_choices_and_badges_map_to_expected_server_fields() {
        let day = InviteExpiryChoice::from_value("24h").to_payload(false);
        assert!(!day.rotate);
        assert_eq!(day.expires_in_hours, Some(24));
        assert!(!day.never_expires);

        let never = InviteExpiryChoice::from_value("never").to_payload(true);
        assert!(never.rotate);
        assert_eq!(never.expires_in_hours, None);
        assert!(never.never_expires);

        assert_eq!(format_invite_expiry_badge(None), "Never expires");
        assert_eq!(
            format_invite_expiry_badge(Some("2026-12-29T18:00:00.000Z")),
            "Expires 2026-12-29"
        );
    }
}
