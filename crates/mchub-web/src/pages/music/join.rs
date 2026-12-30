//! `/music/join/{code}` Collaborative playlist & Listen Together join page.
//!
//! Handles both collaborative playlist invite codes
//! (6–32 chars) and active 6-character Listen Together room codes cleanly, with explicit
//! expired, revoked, invalid, and rate-limited states.

use leptos::prelude::*;
use mchub_models::{MusicPartyParticipant, MusicPartyRoom, MusicPlaylistSummary, UserSummary};
use wasm_bindgen_futures::spawn_local;

use crate::api::{api_get, api_post_empty, encode_uri_component};
use crate::components::{Avatar, Callout};
use crate::icons::{Icon, IconName};
use crate::music::components::{MusicArtwork, MusicArtworkShape, MusicBackLink};
use crate::music::social::{
    extract_invite_code_from_input, normalize_party_code, normalize_playlist_invite_code,
    reset_host_only_notice, SnapshotSource,
};
use crate::music::state::music_ctx;
use crate::music::ui::{MusicLoading, MusicLoadingKind};
use crate::pages::music::library::count_label;

#[derive(Clone, Debug, PartialEq, Eq)]
enum JoinPageMode {
    Probing,
    InvalidCode,
    ListenTogetherRoom(MusicPartyRoom),
    PlaylistInvite { code: String },
    RateLimited { message: String },
}

fn participant_user(p: &MusicPartyParticipant) -> UserSummary {
    let has_avatar = p
        .avatar_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    UserSummary {
        id: p.user_id.clone(),
        username: p.username.clone(),
        display_name: p.display_name.clone(),
        is_admin: false,
        has_avatar,
        avatar_url: p.avatar_url.clone(),
    }
}

/// Classifies an invite-join HTTP error into a clear title and user-facing explanation.
pub fn describe_join_error(
    status: u16,
    code: &str,
    fallback_message: &str,
) -> (&'static str, String) {
    if status == 410 || code == "invite_expired" {
        return (
            "Invite link expired",
            "This invite link has expired. Ask the playlist owner to create or rotate a new link."
                .to_string(),
        );
    }
    if status == 429 {
        return (
            "Too many attempts",
            "You have tried several invite codes recently. Wait a minute and try again."
                .to_string(),
        );
    }
    if status == 404 {
        return (
            "Invite not found",
            "This invite link is invalid, revoked, or no longer active.".to_string(),
        );
    }
    (
        "Could not join",
        if fallback_message.trim().is_empty() {
            "Something went wrong. Please try again.".to_string()
        } else {
            fallback_message.to_string()
        },
    )
}

#[component]
pub fn MusicJoinPage(code: String) -> impl IntoView {
    let app = crate::app();
    let music = music_ctx();
    let raw_code = StoredValue::new(code);

    let mode = RwSignal::new(JoinPageMode::Probing);
    let busy = RwSignal::new(false);
    let join_err = RwSignal::new(None::<(&'static str, String)>);
    let manual_input = RwSignal::new(String::new());
    let manual_err = RwSignal::new(None::<String>);

    // Inspect the code once on mount: if it matches a 6-char Listen Together room code,
    // probe `GET /api/hub/music/parties/{code}` to see if a live room exists; otherwise
    // treat it as a collaborative playlist invite code.
    Effect::new(move |_| {
        let raw = raw_code.get_value();
        let extracted =
            extract_invite_code_from_input(&raw).unwrap_or_else(|| raw.trim().to_string());
        let Some(clean_invite) = normalize_playlist_invite_code(&extracted) else {
            mode.set(JoinPageMode::InvalidCode);
            return;
        };

        if let Some(party_code) = normalize_party_code(&clean_invite) {
            mode.set(JoinPageMode::Probing);
            spawn_local(async move {
                let url = format!(
                    "/api/hub/music/parties/{}",
                    encode_uri_component(&party_code)
                );
                match api_get::<MusicPartyRoom>(&url).await {
                    Ok(room) => {
                        let _ = mode.try_set(JoinPageMode::ListenTogetherRoom(room));
                    }
                    Err(err) if err.status == 429 => {
                        let _ = mode.try_set(JoinPageMode::RateLimited {
                            message: err.message,
                        });
                    }
                    Err(_) => {
                        let _ = mode.try_set(JoinPageMode::PlaylistInvite { code: clean_invite });
                    }
                }
            });
        } else {
            mode.set(JoinPageMode::PlaylistInvite { code: clean_invite });
        }
    });

    let join_playlist = move |invite_code: String| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        join_err.set(None);
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/playlists/join/{}",
                encode_uri_component(&invite_code)
            );
            let res = api_post_empty::<MusicPlaylistSummary>(&url).await;
            let _ = busy.try_set(false);
            match res {
                Ok(summary) => {
                    app.show_toast("ok", format!("Joined \"{}\".", summary.title));
                    app.navigate(&format!(
                        "/music/playlist/{}",
                        encode_uri_component(&summary.id)
                    ));
                }
                Err(err) => {
                    let (title, body) = describe_join_error(err.status, &err.code, &err.message);
                    let _ = join_err.try_set(Some((title, body)));
                }
            }
        });
    };

    let join_party = move |party_code: String| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        join_err.set(None);
        if let Some(m) = music {
            m.unlock_for_upcoming_play();
        }
        let req_started_local_ms = js_sys::Date::now() as i64;
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/parties/{}/join",
                encode_uri_component(&party_code)
            );
            let res = api_post_empty::<MusicPartyRoom>(&url).await;
            let page_alive = busy.try_set(false).is_none();
            match res {
                Ok(room) => {
                    let Some(m) = music else {
                        if page_alive {
                            app.navigate("/music/friends");
                        }
                        return;
                    };
                    if m.party_local_hold.try_set(false).is_none() {
                        reset_host_only_notice();
                        m.apply_party_snapshot(
                            room,
                            SnapshotSource::HttpMutation {
                                req_started_local_ms,
                            },
                        );
                        if page_alive {
                            app.navigate("/music/friends");
                        }
                    }
                }
                Err(err) => {
                    let (title, body) = describe_join_error(err.status, &err.code, &err.message);
                    let _ = join_err.try_set(Some((title, body)));
                }
            }
        });
    };

    let on_manual_submit = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        let raw = manual_input.get_untracked();
        if let Some(code_clean) = extract_invite_code_from_input(&raw) {
            manual_err.set(None);
            app.navigate(&format!(
                "/music/join/{}",
                encode_uri_component(&code_clean)
            ));
        } else {
            manual_err.set(Some(
                "Enter a valid invite code (6–32 letters/numbers) or paste a /music/join/ link."
                    .to_string(),
            ));
        }
    };

    view! {
        <section class="mu-section mu-join-page">
            <MusicBackLink fallback_href="/music/friends" label="Friends" />
            {move || match mode.get() {
                JoinPageMode::Probing => view! {
                    <div class="mu-join-card">
                        <h1 class="mu-page-title">"Looking up your invite…"</h1>
                        <MusicLoading kind=MusicLoadingKind::Rows />
                    </div>
                }
                .into_any(),

                JoinPageMode::InvalidCode => view! {
                    <div class="mu-join-card">
                        <h1 class="mu-page-title">"That invite code doesn't look right"</h1>
                        <p class="mu-detail-facts">
                            "Check the link you were sent, or enter the code of a playlist or a Listen Together room below."
                        </p>
                        <div class="mu-detail-actions">
                            <button
                                type="button"
                                class="af-v2-btn"
                                on:click=move |_| app.navigate("/music/friends")
                            >
                                "Go to Friends"
                            </button>
                            <button
                                type="button"
                                class="af-v2-btn"
                                data-variant="ghost"
                                on:click=move |_| app.navigate("/music/library/playlists")
                            >
                                "Your Playlists"
                            </button>
                        </div>
                    </div>
                }
                .into_any(),

                JoinPageMode::RateLimited { message } => view! {
                    <div class="mu-join-card">
                        <Callout tone="warn" title="Too many attempts" body=message />
                        <div class="mu-detail-actions">
                            <button
                                type="button"
                                class="af-v2-btn"
                                on:click=move |_| app.navigate("/music/friends")
                            >
                                "Back to Friends"
                            </button>
                        </div>
                    </div>
                }
                .into_any(),

                JoinPageMode::ListenTogetherRoom(room) => {
                    let party_code = room.code.clone();
                    let party_code_join = party_code.clone();
                    let host_name = room
                        .participants
                        .iter()
                        .find(|p| p.user_id == room.host_user_id)
                        .map(|p| p.display_name.clone())
                        .unwrap_or_else(|| "Host".to_string());
                    let cur_entry = room.queue.get(room.current_index as usize).cloned();
                    let queue_count = room.queue.len();
                    let shared = room.shared_controls;
                    let participants = room.participants.clone();

                    view! {
                        <div class="mu-join-card">
                            <header class="mu-detail-head">
                                {cur_entry.as_ref().map(|entry| view! {
                                    <div class="mu-detail-cover">
                                        <MusicArtwork
                                            art=entry.track.art.clone()
                                            alt=entry.track.title.clone()
                                            size=240
                                            shape=MusicArtworkShape::Hero
                                        />
                                    </div>
                                })}
                                <div class="mu-detail-meta">
                                    <h1 class="mu-page-title mu-detail-title">
                                        {format!("Join {host_name}'s Listen Together room")}
                                    </h1>
                                    {cur_entry.map(|entry| view! {
                                        <p class="mu-join-now">
                                            {format!(
                                                "{} {} by {}",
                                                if room.is_paused { "Paused on" } else { "Playing" },
                                                entry.track.title,
                                                entry.track.artist_display(),
                                            )}
                                        </p>
                                    })}
                                    <p class="mu-detail-facts">
                                        {format!(
                                            "{} · {} in the queue",
                                            count_label(participants.len() as u64, "listener", "listeners"),
                                            count_label(queue_count as u64, "song", "songs"),
                                        )}
                                    </p>
                                    <p class="mu-detail-facts">
                                        {if shared { "Everyone can control the music." } else { "The host controls the music." }}
                                    </p>
                                    <p class="mu-detail-facts">
                                        "Room code " <span class="mu-join-code">{party_code}</span>
                                    </p>
                                    <div class="mu-detail-actions">
                                        <button
                                            type="button"
                                            class="af-v2-btn-primary"
                                            disabled=move || busy.get()
                                            on:click=move |_| join_party(party_code_join.clone())
                                        >
                                            <Icon name=IconName::Headphones class="af-icon--sm" />
                                            <span>{move || if busy.get() { "Joining…" } else { "Join Listen Together" }}</span>
                                        </button>
                                        <button
                                            type="button"
                                            class="af-v2-btn"
                                            on:click=move |_| app.navigate("/music/friends")
                                        >
                                            "Cancel"
                                        </button>
                                    </div>
                                </div>
                            </header>

                            {move || join_err.get().map(|(title, body)| view! {
                                <Callout tone="bad" title=title body=body />
                            })}

                            <ul class="mu-party-people-list mu-join-people">
                                {participants.into_iter().map(|p| {
                                    let user = participant_user(&p);
                                    let is_h = p.is_host;
                                    view! {
                                        <li class="mu-party-person">
                                            <Avatar user=user size="sm" />
                                            <span class="mu-party-person-name">{p.display_name}</span>
                                            {is_h.then(|| view! { <span class="mu-party-note">"Host"</span> })}
                                        </li>
                                    }
                                }).collect_view()}
                            </ul>
                        </div>
                    }
                    .into_any()
                }

                JoinPageMode::PlaylistInvite { code: invite_code } => {
                    let code_join = invite_code.clone();
                    view! {
                        <div class="mu-join-card">
                            <h1 class="mu-page-title">"Join collaborative playlist"</h1>
                            <p class="mu-detail-facts">
                                "The playlist is added to your Library, and you can add songs to it together."
                            </p>
                            <p class="mu-detail-facts">
                                "Invite code " <span class="mu-join-code">{invite_code}</span>
                            </p>

                            {move || join_err.get().map(|(title, body)| view! {
                                <Callout tone="bad" title=title body=body />
                            })}

                            <div class="mu-detail-actions">
                                <button
                                    type="button"
                                    class="af-v2-btn-primary"
                                    disabled=move || busy.get()
                                    on:click=move |_| join_playlist(code_join.clone())
                                >
                                    <Icon name=IconName::UserPlus class="af-icon--sm" />
                                    <span>{move || if busy.get() { "Joining…" } else { "Join Playlist" }}</span>
                                </button>
                                <button
                                    type="button"
                                    class="af-v2-btn"
                                    data-variant="ghost"
                                    on:click=move |_| app.navigate("/music/friends")
                                >
                                    "Back to Friends"
                                </button>
                            </div>
                        </div>
                    }
                    .into_any()
                }
            }}

            <form class="mu-join-alt-card" on:submit=on_manual_submit>
                <label class="mu-party-note" for="mu-join-alt-input">
                    "Have a different invite code or link?"
                </label>
                <div class="mu-party-join-row">
                    <input
                        id="mu-join-alt-input"
                        type="text"
                        class="af-v2-input mu-party-code-input"
                        placeholder="Invite code or link"
                        maxlength="128"
                        autocomplete="off"
                        prop:value=move || manual_input.get()
                        on:input=move |ev| {
                            manual_input.set(event_target_value(&ev));
                            if manual_err.with_untracked(Option::is_some) {
                                manual_err.set(None);
                            }
                        }
                    />
                    <button
                        type="submit"
                        class="af-v2-btn-primary"
                        disabled=move || manual_input.with(|s| s.trim().is_empty())
                    >
                        "Continue"
                    </button>
                </div>
                {move || manual_err.get().map(|err| view! {
                    <p class="mu-inline-error" role="alert">{err}</p>
                })}
            </form>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_error_classifier_maps_expired_missing_and_rate_limited_states() {
        let (title, body) = describe_join_error(410, "invite_expired", "raw");
        assert_eq!(title, "Invite link expired");
        assert!(body.contains("expired"));

        let (title, _) = describe_join_error(429, "rate_limited", "slow down");
        assert_eq!(title, "Too many attempts");

        let (title, _) = describe_join_error(404, "not_found", "nope");
        assert_eq!(title, "Invite not found");

        let (title, body) = describe_join_error(500, "internal", "Database busy");
        assert_eq!(title, "Could not join");
        assert_eq!(body, "Database busy");
    }
}
