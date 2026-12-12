//! Playback lifecycle reporting cadence, stats polling, and `pagehide` stop beacon (§7.3, §4.4).

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

#[cfg(target_arch = "wasm32")]
use gloo_timers::callback::{Interval, Timeout};
#[cfg(target_arch = "wasm32")]
use leptos::prelude::*;
#[cfg(target_arch = "wasm32")]
use mchub_models::{
    player_paths, PlaybackEventResponse, PlaybackServerStats, PLAYER_PAUSED_PING_INTERVAL_SECS,
    PLAYER_PROGRESS_INTERVAL_SECS,
};
use mchub_models::{secs_to_ticks, ticks_to_secs, PlaybackEventKind, PlaybackEventRequest};

#[cfg(target_arch = "wasm32")]
use crate::api;

#[cfg(target_arch = "wasm32")]
use super::bridge;
#[cfg(target_arch = "wasm32")]
use super::controller::PlayerController;

#[cfg(target_arch = "wasm32")]
const VOLUME_DEBOUNCE_MS: u32 = 500;
#[cfg(target_arch = "wasm32")]
const STATS_POLL_INTERVAL_MS: u32 = 5_000;

/// Current player values folded into each `PlaybackEventRequest`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EventSnapshot {
    pub position_secs: f64,
    pub is_paused: bool,
    pub is_muted: bool,
    pub volume: f64,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub playback_rate: f64,
}

/// Convert a `<video>` element clock plus any transcoding offset into media-timeline seconds.
pub(crate) fn media_timeline_secs(video_time_secs: f64, transcoding_offset_ticks: i64) -> f64 {
    let base = if video_time_secs.is_finite() && video_time_secs > 0.0 {
        video_time_secs
    } else {
        0.0
    };
    (base + ticks_to_secs(transcoding_offset_ticks)).max(0.0)
}

/// Convert a `<video>` element clock plus any transcoding offset into Jellyfin 100 ns ticks.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn media_timeline_ticks(video_time_secs: f64, transcoding_offset_ticks: i64) -> i64 {
    secs_to_ticks(media_timeline_secs(
        video_time_secs,
        transcoding_offset_ticks,
    ))
}

pub(crate) fn build_event_request(
    kind: PlaybackEventKind,
    snap: EventSnapshot,
    failed: bool,
) -> PlaybackEventRequest {
    let volume_clamped = if snap.volume.is_finite() {
        snap.volume.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let rate = if snap.playback_rate.is_finite() && snap.playback_rate > 0.0 {
        snap.playback_rate as f32
    } else {
        1.0
    };
    PlaybackEventRequest {
        kind,
        position_ticks: secs_to_ticks(snap.position_secs),
        is_paused: snap.is_paused,
        is_muted: snap.is_muted,
        volume_level: (volume_clamped * 100.0).round() as u8,
        audio_stream_index: snap.audio_stream_index,
        subtitle_stream_index: snap.subtitle_stream_index,
        playback_rate: rate,
        failed: matches!(kind, PlaybackEventKind::Stop) && failed,
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn snapshot_from_controller(ctrl: PlayerController, is_paused: bool) -> EventSnapshot {
    EventSnapshot {
        position_secs: ctrl.position_secs.try_get_untracked().unwrap_or(0.0),
        is_paused,
        is_muted: ctrl.muted.try_get_untracked().unwrap_or(false),
        volume: ctrl.volume.try_get_untracked().unwrap_or(1.0),
        audio_stream_index: ctrl.selected_audio.try_get_untracked().flatten(),
        subtitle_stream_index: ctrl.selected_subtitle.try_get_untracked().flatten(),
        playback_rate: ctrl.playback_rate.try_get_untracked().unwrap_or(1.0),
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct SessionReporter {
    instance_id: u64,
    op_gen: u64,
    item_id: String,
    handle: String,
    start_sent: bool,
    stop_sent: bool,
    progress_timer: Option<Interval>,
    ping_timer: Option<Interval>,
    volume_debounce: Option<Timeout>,
    stats_timer: Option<Interval>,
}

#[cfg(target_arch = "wasm32")]
impl SessionReporter {
    pub(crate) fn new(instance_id: u64, op_gen: u64, item_id: String, handle: String) -> Self {
        Self {
            instance_id,
            op_gen,
            item_id,
            handle,
            start_sent: false,
            stop_sent: false,
            progress_timer: None,
            ping_timer: None,
            volume_debounce: None,
            stats_timer: None,
        }
    }

    pub(crate) fn handle(&self) -> &str {
        &self.handle
    }

    pub(crate) fn start_sent(&self) -> bool {
        self.start_sent
    }

    pub(crate) fn stop_sent(&self) -> bool {
        self.stop_sent
    }

    pub(crate) fn mark_started_and_send(&mut self, ctrl: PlayerController, snap: EventSnapshot) {
        if self.stop_sent {
            return;
        }
        if !self.start_sent {
            self.start_sent = true;
            self.send_now(PlaybackEventKind::Start, snap, false);
        }
        self.set_playing_cadence(ctrl);
    }

    pub(crate) fn set_playing_cadence(&mut self, ctrl: PlayerController) {
        self.ping_timer = None;
        if self.stop_sent || self.progress_timer.is_some() {
            return;
        }
        let instance_id = self.instance_id;
        let op_gen = self.op_gen;
        let item_id = self.item_id.clone();
        let handle = self.handle.clone();
        let interval = Interval::new(PLAYER_PROGRESS_INTERVAL_SECS * 1000, move || {
            let snap = snapshot_from_controller(ctrl, false);
            dispatch_event(
                instance_id,
                op_gen,
                item_id.clone(),
                handle.clone(),
                build_event_request(PlaybackEventKind::Progress, snap, false),
            );
        });
        self.progress_timer = Some(interval);
    }

    pub(crate) fn set_paused_cadence(&mut self, ctrl: PlayerController) {
        self.progress_timer = None;
        if self.stop_sent || self.ping_timer.is_some() {
            return;
        }
        let instance_id = self.instance_id;
        let op_gen = self.op_gen;
        let item_id = self.item_id.clone();
        let handle = self.handle.clone();
        let interval = Interval::new(PLAYER_PAUSED_PING_INTERVAL_SECS * 1000, move || {
            let snap = snapshot_from_controller(ctrl, true);
            dispatch_event(
                instance_id,
                op_gen,
                item_id.clone(),
                handle.clone(),
                build_event_request(PlaybackEventKind::Ping, snap, false),
            );
        });
        self.ping_timer = Some(interval);
    }

    pub(crate) fn send_now(&self, kind: PlaybackEventKind, snap: EventSnapshot, failed: bool) {
        if self.stop_sent && kind != PlaybackEventKind::Stop {
            return;
        }
        dispatch_event(
            self.instance_id,
            self.op_gen,
            self.item_id.clone(),
            self.handle.clone(),
            build_event_request(kind, snap, failed),
        );
    }

    pub(crate) fn schedule_volume_change(&mut self, ctrl: PlayerController, is_paused: bool) {
        if self.stop_sent || !self.start_sent {
            return;
        }
        let instance_id = self.instance_id;
        let op_gen = self.op_gen;
        let item_id = self.item_id.clone();
        let handle = self.handle.clone();
        let timer = Timeout::new(VOLUME_DEBOUNCE_MS, move || {
            let snap = snapshot_from_controller(ctrl, is_paused);
            dispatch_event(
                instance_id,
                op_gen,
                item_id,
                handle,
                build_event_request(PlaybackEventKind::VolumeChange, snap, false),
            );
        });
        self.volume_debounce = Some(timer);
    }

    pub(crate) fn set_stats_polling(&mut self, ctrl: PlayerController, enabled: bool) {
        if !enabled || self.stop_sent {
            self.stats_timer = None;
            return;
        }
        if self.stats_timer.is_some() {
            return;
        }
        let fetch_once = {
            let item_id = self.item_id.clone();
            let handle = self.handle.clone();
            let instance_id = self.instance_id;
            let op_gen = self.op_gen;
            move || {
                let url = player_paths::playback_stats(&item_id, &handle);
                let handle_clone = handle.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    match api::api_get::<PlaybackServerStats>(&url).await {
                        Ok(server_stats) => {
                            if super::engine::is_generation_current(instance_id, op_gen) {
                                let _ = ctrl.stats.try_update(|s| s.server = Some(server_stats));
                            }
                        }
                        Err(err) if err.status == 404 && err.code == "handle_expired" => {
                            super::engine::on_handle_expired(instance_id, op_gen, &handle_clone);
                        }
                        Err(_) => {}
                    }
                });
            }
        };
        fetch_once();
        self.stats_timer = Some(Interval::new(STATS_POLL_INTERVAL_MS, fetch_once));
    }

    pub(crate) fn send_stop(&mut self, snap: EventSnapshot, failed: bool) {
        if self.stop_sent {
            return;
        }
        self.stop_sent = true;
        self.clear_timers();
        let payload = build_event_request(PlaybackEventKind::Stop, snap, failed);
        let url = player_paths::playback_events(&self.item_id, &self.handle);
        wasm_bindgen_futures::spawn_local(async move {
            let _ = api::api_post::<_, PlaybackEventResponse>(&url, &payload).await;
        });
    }

    pub(crate) fn send_stop_beacon(&mut self, snap: EventSnapshot) {
        if self.stop_sent {
            return;
        }
        self.stop_sent = true;
        self.clear_timers();
        let payload = build_event_request(PlaybackEventKind::Stop, snap, false);
        if let Ok(json) = serde_json::to_string(&payload) {
            let url = player_paths::playback_events(&self.item_id, &self.handle);
            let _ = bridge::send_stop_beacon(&url, &json);
        }
    }

    /// Retire this reporter during a `replaces_handle` stream switch without sending `Stop`.
    pub(crate) fn retire_replaced(&mut self) {
        self.stop_sent = true;
        self.clear_timers();
    }

    fn clear_timers(&mut self) {
        self.progress_timer = None;
        self.ping_timer = None;
        self.volume_debounce = None;
        self.stats_timer = None;
    }
}

#[cfg(target_arch = "wasm32")]
fn dispatch_event(
    instance_id: u64,
    op_gen: u64,
    item_id: String,
    handle: String,
    payload: PlaybackEventRequest,
) {
    let url = player_paths::playback_events(&item_id, &handle);
    let is_stop = payload.kind == PlaybackEventKind::Stop;
    wasm_bindgen_futures::spawn_local(async move {
        match api::api_post::<_, PlaybackEventResponse>(&url, &payload).await {
            Ok(resp) if !is_stop && !resp.handle_alive => {
                super::engine::on_handle_expired(instance_id, op_gen, &handle);
            }
            Err(err) if !is_stop && err.status == 404 && err.code == "handle_expired" => {
                super::engine::on_handle_expired(instance_id, op_gen, &handle);
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::TICKS_PER_SECOND;

    #[test]
    fn timeline_conversions_apply_transcoding_offset() {
        assert!((media_timeline_secs(12.5, 30 * TICKS_PER_SECOND) - 42.5).abs() < 1e-9);
        assert_eq!(
            media_timeline_ticks(12.5, 30 * TICKS_PER_SECOND),
            425_000_000
        );
        assert_eq!(
            media_timeline_ticks(-5.0, 10 * TICKS_PER_SECOND),
            100_000_000
        );
        assert_eq!(media_timeline_ticks(f64::NAN, 0), 0);
        assert_eq!(media_timeline_ticks(5.0, -20 * TICKS_PER_SECOND), 0);
    }

    #[test]
    fn build_event_request_clamps_volume_and_gates_failed_flag() {
        let snap = EventSnapshot {
            position_secs: 91.25,
            is_paused: true,
            is_muted: false,
            volume: 1.4,
            audio_stream_index: Some(1),
            subtitle_stream_index: Some(3),
            playback_rate: 1.5,
        };
        let progress = build_event_request(PlaybackEventKind::Progress, snap, true);
        assert_eq!(progress.position_ticks, 912_500_000);
        assert_eq!(progress.volume_level, 100);
        assert!(!progress.failed);
        assert_eq!(progress.audio_stream_index, Some(1));
        assert_eq!(progress.subtitle_stream_index, Some(3));

        let stop = build_event_request(PlaybackEventKind::Stop, snap, true);
        assert!(stop.failed);
    }
}
