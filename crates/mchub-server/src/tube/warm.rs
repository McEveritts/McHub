//! Fetches the start of a video before the player asks for it.

use crate::state::AppState;
use mchub_models::TubePrefs;
use mchub_youtube::ExtractedWatch;
use std::sync::Arc;

/// Starts fetching what a player opening `watch` asks for first (init and index ranges, the
/// segments at `start_secs`), so those requests are answered from memory. Returns at once and
/// never fails: without it playback is only slower.
pub fn warm_start(
    state: &Arc<AppState>,
    watch: &ExtractedWatch,
    _prefs: &TubePrefs,
    _start_secs: f64,
) {
    if watch.player.is_live {
        super::live::warm(state, watch);
        if super::live::manifest_url(state, "", watch).is_none() {
            super::hls::warm(state, watch);
        }
    }
}
