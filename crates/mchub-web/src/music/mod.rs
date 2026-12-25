//! Music in the browser: player state, audio bridge, Listen Together and shared components.

pub mod audio;
pub mod audio_settings;
pub mod bridge;
pub mod components;
pub mod credits;
pub mod library_side;
pub mod lyrics;
pub mod mini_player;
pub mod now_playing;
pub mod player_host;
pub mod playlist_picker;
pub mod queue;
pub mod queue_drawer;
pub mod share_sheet;
pub mod social;
pub mod state;
pub mod tint;
pub mod ui;

pub use crate::pages::music::is_music_path;
pub use state::{
    music_ctx, provide_music_context, MusicLoadState, MusicPlayerMode, MusicRemoteHandoff,
    MusicStationSeed, MusicUiContext, PlayTicket,
};
