//! Media Session metadata/handlers and Screen Wake Lock wrapper (§7.8).

#![cfg(target_arch = "wasm32")]

use leptos::prelude::*;
use mchub_models::PlayerItem;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use super::bridge;
use super::controller::PlayerController;
use crate::playback_arbiter::{playback_arbiter, MediaSessionLease, PlayerSource};

const POSITION_THROTTLE_MS: f64 = 1000.0;

pub(crate) struct MediaSessionGuard {
    lease: Option<MediaSessionLease>,
    closures: Vec<Closure<dyn FnMut()>>,
    seek_closures: Vec<Closure<dyn FnMut(f64)>>,
    last_position_update_ms: f64,
}

impl MediaSessionGuard {
    pub(crate) fn install(ctrl: PlayerController) -> Self {
        let lease = playback_arbiter().claim(PlayerSource::Jellyfin);
        let on_play = Closure::<dyn FnMut()>::new(move || ctrl.play());
        let on_pause = Closure::<dyn FnMut()>::new(move || ctrl.pause());
        let on_prev = Closure::<dyn FnMut()>::new(move || ctrl.play_previous());
        let on_next = Closure::<dyn FnMut()>::new(move || ctrl.play_next());
        let on_stop =
            Closure::<dyn FnMut()>::new(move || super::engine::stop_from_media_session(ctrl));

        let on_seek_back = Closure::<dyn FnMut(f64)>::new(move |offset: f64| {
            let delta = if offset.is_finite() && offset > 0.0 {
                offset
            } else {
                ctrl.prefs
                    .try_with_untracked(|p| f64::from(p.skip_back_secs))
                    .unwrap_or(10.0)
            };
            ctrl.seek_by(-delta);
        });
        let on_seek_fwd = Closure::<dyn FnMut(f64)>::new(move |offset: f64| {
            let delta = if offset.is_finite() && offset > 0.0 {
                offset
            } else {
                ctrl.prefs
                    .try_with_untracked(|p| f64::from(p.skip_forward_secs))
                    .unwrap_or(30.0)
            };
            ctrl.seek_by(delta);
        });
        let on_seek_to = Closure::<dyn FnMut(f64)>::new(move |target: f64| {
            if target.is_finite() {
                ctrl.seek_to(target);
            }
        });

        let guard = Self {
            lease: Some(lease),
            closures: vec![on_play, on_pause, on_prev, on_next, on_stop],
            seek_closures: vec![on_seek_back, on_seek_fwd, on_seek_to],
            last_position_update_ms: 0.0,
        };
        guard.install_handlers_if_current();
        guard
    }

    fn is_current(&self) -> bool {
        self.lease
            .as_ref()
            .is_some_and(MediaSessionLease::is_current)
    }

    fn install_handlers_if_current(&self) {
        if !self.is_current() {
            return;
        }
        bridge::set_media_session_handlers(
            self.closures[0].as_ref().unchecked_ref(),
            self.closures[1].as_ref().unchecked_ref(),
            self.seek_closures[0].as_ref().unchecked_ref(),
            self.seek_closures[1].as_ref().unchecked_ref(),
            self.seek_closures[2].as_ref().unchecked_ref(),
            self.closures[2].as_ref().unchecked_ref(),
            self.closures[3].as_ref().unchecked_ref(),
            self.closures[4].as_ref().unchecked_ref(),
        );
    }

    /// Re-claims `PlayerSource::Jellyfin` if another player took focus while Jellyfin was paused.
    /// Returns `true` when ownership changed and metadata should be re-applied.
    pub(crate) fn ensure_lease(&mut self) -> bool {
        if self.is_current() {
            return false;
        }
        self.lease = Some(playback_arbiter().claim(PlayerSource::Jellyfin));
        self.install_handlers_if_current();
        true
    }

    pub(crate) fn set_metadata(&self, item: &PlayerItem) {
        if !self.is_current() {
            return;
        }
        let artist = item
            .series_name
            .clone()
            .or_else(|| item.year.map(|y| y.to_string()))
            .unwrap_or_default();
        let album = item
            .season_number
            .map(|s| format!("Season {s}"))
            .unwrap_or_default();
        let artwork = item.image_url.as_deref().unwrap_or("");
        bridge::set_media_session_metadata(&item.title, &artist, &album, artwork);
    }

    pub(crate) fn set_playback_state(&self, state: &str) {
        if !self.is_current() {
            return;
        }
        bridge::set_media_session_playback_state(state);
    }

    pub(crate) fn update_position(
        &mut self,
        duration: Option<f64>,
        rate: f64,
        position: f64,
        is_live: bool,
        force: bool,
        now_ms: f64,
    ) {
        if is_live || !self.is_current() {
            return;
        }
        let Some(duration) = duration.filter(|d| d.is_finite() && *d > 0.0) else {
            return;
        };
        if !force && now_ms - self.last_position_update_ms < POSITION_THROTTLE_MS {
            return;
        }
        self.last_position_update_ms = now_ms;
        bridge::set_media_session_position_state(duration, rate, position);
    }
}

impl Drop for MediaSessionGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            lease.release_and_clear(bridge::clear_media_session);
        }
    }
}

pub(crate) fn acquire_wake_lock() {
    let _ = bridge::request_wake_lock();
}

pub(crate) fn release_wake_lock() {
    bridge::release_wake_lock();
}
