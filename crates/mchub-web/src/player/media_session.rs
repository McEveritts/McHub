//! Media Session metadata/handlers and Screen Wake Lock wrapper (§7.8).

#![cfg(target_arch = "wasm32")]

use leptos::prelude::*;
use mchub_models::PlayerItem;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

use super::bridge;
use super::controller::PlayerController;

const POSITION_THROTTLE_MS: f64 = 1000.0;

pub(crate) struct MediaSessionGuard {
    _closures: Vec<Closure<dyn FnMut()>>,
    _seek_closures: Vec<Closure<dyn FnMut(f64)>>,
    last_position_update_ms: f64,
}

impl MediaSessionGuard {
    pub(crate) fn install(ctrl: PlayerController) -> Self {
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

        bridge::set_media_session_handlers(
            on_play.as_ref().unchecked_ref(),
            on_pause.as_ref().unchecked_ref(),
            on_seek_back.as_ref().unchecked_ref(),
            on_seek_fwd.as_ref().unchecked_ref(),
            on_seek_to.as_ref().unchecked_ref(),
            on_prev.as_ref().unchecked_ref(),
            on_next.as_ref().unchecked_ref(),
            on_stop.as_ref().unchecked_ref(),
        );

        Self {
            _closures: vec![on_play, on_pause, on_prev, on_next, on_stop],
            _seek_closures: vec![on_seek_back, on_seek_fwd, on_seek_to],
            last_position_update_ms: 0.0,
        }
    }

    pub(crate) fn set_metadata(&self, item: &PlayerItem) {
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
        bridge::set_media_session_playback_state(state);
    }

    pub(crate) fn update_position(
        &mut self,
        duration: Option<f64>,
        rate: f64,
        position: f64,
        is_live: bool,
        force: bool,
    ) {
        if is_live {
            return;
        }
        let Some(duration) = duration.filter(|d| d.is_finite() && *d > 0.0) else {
            return;
        };
        let now = js_sys::Date::now();
        if !force && now - self.last_position_update_ms < POSITION_THROTTLE_MS {
            return;
        }
        self.last_position_update_ms = now;
        bridge::set_media_session_position_state(duration, rate, position);
    }
}

impl Drop for MediaSessionGuard {
    fn drop(&mut self) {
        bridge::clear_media_session();
    }
}

pub(crate) fn acquire_wake_lock() {
    let _ = bridge::request_wake_lock();
}

pub(crate) fn release_wake_lock() {
    bridge::release_wake_lock();
}
