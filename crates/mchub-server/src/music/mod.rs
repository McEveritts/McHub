//! McHub Music server subsystem (`/api/hub/music/*`).
//!
//! `api_router()` merges the routers of the modules below; each module owns its own routes.

pub mod admin;
pub mod catalog;
pub mod dedup;
pub mod demo;
mod demo_art;
pub mod importer;
pub mod library;
pub mod party;
pub mod personal;
pub mod playback;
pub mod playlists;
pub mod prefs;
pub mod resolve;
pub mod smart;
pub mod social;
pub mod song_cache;
pub mod store;

use crate::chat::ChatHub;
use crate::config::Config;
use crate::db::Db;
use crate::error::ApiError;
use crate::state::AppState;
use crate::tube::service::TubeAuthUser;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::Router;
use mchub_models::{MusicStatus, UserSummary};
use std::sync::Arc;

/// Builds the `/api/hub/music` router by merging only disjoint sub-routers.
pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .merge(playback::router())
        .merge(catalog::router())
        .merge(library::router())
        .merge(playlists::router())
        .merge(prefs::router())
        .merge(personal::router())
        .merge(social::router())
        .merge(demo::router())
}

/// Shared `501 not_implemented` helper for foundation route stubs until their owner replaces them.
pub fn not_implemented(message: impl Into<String>) -> ApiError {
    ApiError::with_code(StatusCode::NOT_IMPLEMENTED, "not_implemented", message)
}

fn music_disabled_error() -> ApiError {
    ApiError::with_code(
        StatusCode::SERVICE_UNAVAILABLE,
        "music_disabled",
        "Music is disabled on this server",
    )
}

fn music_forbidden_error() -> ApiError {
    ApiError::with_code(
        StatusCode::FORBIDDEN,
        "music_access_disabled",
        "Music access has been disabled for your account",
    )
}

/// Authenticated, music-enabled viewer.
///
/// Rejections:
/// - `401 unauthorized` without a valid session
/// - `503 music_disabled` when `MUSIC_ENABLED=false` or `TUBE_ENABLED=false`
/// - `403 music_access_disabled` when an admin disabled YouTube/Music access for this user
#[derive(Clone, Debug)]
pub struct MusicAuthUser {
    pub user_id: String,
    pub token_hash: String,
    pub user: UserSummary,
}

impl MusicAuthUser {
    pub fn session_key(&self) -> &str {
        &self.token_hash
    }
}

impl FromRequestParts<Arc<AppState>> for MusicAuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        if !state.config.music.enabled || !state.config.tube.enabled {
            return Err(music_disabled_error());
        }
        match TubeAuthUser::from_request_parts(parts, state).await {
            Ok(tube_auth) => Ok(Self {
                user_id: tube_auth.user_id,
                token_hash: tube_auth.token_hash,
                user: tube_auth.user,
            }),
            Err(err) if err.status_code() == StatusCode::FORBIDDEN => Err(music_forbidden_error()),
            Err(err) => Err(err),
        }
    }
}

/// Top-level Music service container held in [`AppState`].
pub struct MusicService {
    pub store: store::MusicStore,
    pub party: party::MusicPartyHub,
    pub song_cache: song_cache::MusicSongCache,
    pub personal: Arc<personal::PersonalRefreshCoordinator>,
    enabled: bool,
    tube_enabled: bool,
    demo_mode: bool,
}

impl MusicService {
    pub fn new(config: &Config, db: Db) -> Self {
        let store = store::MusicStore::new(db);
        if config.music.enabled && config.tube.enabled {
            match store.repair_duplicates() {
                Ok(report) if report.tracks_removed > 0 => {
                    tracing::info!(
                        groups_merged = report.groups_merged,
                        tracks_removed = report.tracks_removed,
                        "Repaired duplicate music tracks on startup"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to repair duplicate music tracks on startup");
                }
            }
        }
        Self {
            store,
            party: party::MusicPartyHub::new(),
            song_cache: song_cache::MusicSongCache::new(&config.music, &config.data_dir),
            personal: Arc::new(personal::PersonalRefreshCoordinator::new()),
            enabled: config.music.enabled,
            tube_enabled: config.tube.enabled,
            demo_mode: config.demo_mode,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled && self.tube_enabled
    }

    /// Computes [`MusicStatus`] for one user given their `users.tube_enabled` flag.
    pub fn status_for_user(&self, user_tube_enabled: bool) -> MusicStatus {
        let enabled = self.is_enabled();
        MusicStatus {
            enabled,
            allowed: enabled && user_tube_enabled,
            song_cache: enabled && self.song_cache.enabled(),
        }
    }

    /// Removes `user_id` from every active Music Listen Together room and broadcasts state.
    pub fn leave_all_parties_and_broadcast(&self, chat: &ChatHub, user_id: &str) {
        for room in self.party.leave_all_rooms(user_id) {
            party::MusicPartyHub::broadcast_room_state_to(chat, &room, &[user_id]);
        }
    }

    /// Periodic 30-second reaper hook (idle Listen Together rooms).
    pub fn prune_idle(&self) -> usize {
        self.party.prune_expired()
    }

    /// Periodic 15-minute hook: optional server song cache, and songs marked as unavailable.
    pub fn prune_caches(&self) -> usize {
        if self.is_enabled() && !self.demo_mode {
            if let Err(err) = self.store.forget_old_unavailable() {
                tracing::warn!(error = %err, "Failed to give unavailable songs another chance");
            }
        }
        self.song_cache.prune()
    }
}
