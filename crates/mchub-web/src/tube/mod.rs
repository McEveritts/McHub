//! Native self-contained YouTube WASM frontend engine (Shaka bridge, SponsorBlock timer, queue, importer, routing).
//!
//! - [`branding`]: community titles and thumbnails that arrive after their list.
//! - [`bridge`]: typed `wasm-bindgen` bindings for `/js/tube-bridge.js` (Shaka Player 5.3.8 with
//!   native `TextTrack` captions, PiP, fullscreen, Media Session, beacons) + host no-op stubs.
//! - [`sponsorblock`]: pure SponsorBlock decision engine (auto-skip, prompts, mute, timers).
//! - [`queue`]: play queue, "still watching?" guard, per-device `localStorage` prefs.
//! - [`import_review`]: pure grouping, counting and optimistic-tick logic for the import review.
//! - [`importer`]: Takeout / NewPipe / Piped import parsers and byte-budgeted upload batches.
//! - [`routing`]: `/youtube/*` + YouTube-shaped URL routing (never claims Jellyfin `/watch/{id}`).
//! - [`seen`]: which suggested cards were actually on screen.
//! - [`subscriptions`]: pure subscription filtering, sorting, grouping, date parsing, and restore batching.

pub mod branding;
pub mod bridge;
pub mod import_review;
pub mod importer;
pub mod player_host;
pub mod queue;
pub mod routing;
pub mod seen;
pub mod sponsorblock;
pub mod state;
pub mod subscriptions;

pub use routing::{is_youtube_path, parse_tube_view, TubeView};
pub use state::{provide_tube_context, tube_ctx, TubePlayerMode, TubeUiContext};
