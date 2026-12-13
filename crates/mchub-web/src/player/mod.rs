//! Native McHub player (`/watch/{item_id}`). See `docs/NATIVE_PLAYER.md`.
//!
//! - [`controller`]: the reactive contract between the engine and the UI.
//! - [`engine`]: playback lifecycle, negotiation, stream attachment, switching, and recovery.
//! - [`session`]: Jellyfin session event cadence, stats polling, and `pagehide` stop beacon.
//! - [`capabilities`]: cached browser decode/container/MSE/HDR capability probe.
//! - [`subtitles`]: text-cue normalisation/scheduling, jassub (ASS), libbitsub (bitmap), and iOS tracks.
//! - [`prefs`]: debounced `localStorage` preferences and cached auto-quality bitrate.
//! - [`media_session`]: Media Session metadata/actions and screen wake lock.
//! - [`bridge`]: thin `wasm-bindgen` declarations for `/js/player-bridge.js`.
//! - [`preview`]: demo-only simulated backend (`PublicConfig.demo_mode && id.starts_with("preview-")`).
//! - [`ui`]: the player surface and OSD (reads controller signals, calls commands).
//! - [`integrations`]: watch-party chat panel and the "Report a problem" flow.

mod bridge;
mod capabilities;
pub mod controller;
mod engine;
pub mod integrations;
mod media_session;
mod prefs;
mod preview;
mod session;
mod subtitles;
pub mod syncplay;
pub mod ui;

pub use controller::*;
