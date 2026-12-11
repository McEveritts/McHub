//! Native McHub player (`/watch/{item_id}`). See `docs/NATIVE_PLAYER.md`.
//!
//! - [`controller`]: the reactive contract between the engine and the UI.
//! - [`preview`]: simulated engine used until the real engine lands (removed by the engine).
//! - [`ui`]: the player surface and OSD (reads controller signals, calls commands).
//! - [`integrations`]: watch-party chat panel and the "Report a problem" flow.

pub mod controller;
pub mod integrations;
mod preview;
pub mod ui;

pub use controller::*;
