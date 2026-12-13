//! Shared DTOs and WebSocket protocol messages for Synchronized Watch Party (SyncPlay Rooms).

use serde::{Deserialize, Serialize};

pub const SYNCPLAY_CODE_LEN: usize = 6;
pub const SYNCPLAY_MAX_ROOMS: usize = 64;
pub const SYNCPLAY_MAX_PARTICIPANTS_PER_ROOM: usize = 32;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncPlayParticipant {
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub is_host: bool,
    pub is_buffering: bool,
    pub joined_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncPlayRoomSummary {
    pub code: String,
    pub item_id: String,
    pub item_title: String,
    pub host_user_id: String,
    pub host_name: String,
    pub participant_count: usize,
    pub shared_controls: bool,
    pub is_paused: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SyncPlayRoomState {
    pub code: String,
    pub item_id: String,
    pub item_title: String,
    pub host_user_id: String,
    pub shared_controls: bool,
    pub is_paused: bool,
    pub position_ticks: i64,
    pub playback_rate: f64,
    pub updated_at_ms: i64,
    pub revision: u64,
    pub participants: Vec<SyncPlayParticipant>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CreateSyncPlayRoomRequest {
    pub item_id: String,
    #[serde(default)]
    pub item_title: Option<String>,
    #[serde(default)]
    pub shared_controls: bool,
    #[serde(default)]
    pub position_ticks: i64,
    #[serde(default)]
    pub is_paused: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncPlayRoomsResponse {
    pub rooms: Vec<SyncPlayRoomSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeaveSyncPlayRoomResponse {
    pub ok: bool,
    pub code: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncPlayClientMessage {
    Play {
        position_ticks: i64,
    },
    Pause {
        position_ticks: i64,
    },
    Seek {
        position_ticks: i64,
    },
    SetRate {
        playback_rate: f64,
        position_ticks: i64,
    },
    SwitchItem {
        item_id: String,
        #[serde(default)]
        item_title: Option<String>,
        #[serde(default)]
        position_ticks: i64,
    },
    SetBuffering {
        is_buffering: bool,
    },
    SetSharedControls {
        shared_controls: bool,
    },
    Ping {
        client_ms: i64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum SyncPlayServerMessage {
    State {
        room: SyncPlayRoomState,
        server_now_ms: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action_summary: Option<String>,
    },
    Pong {
        client_ms: i64,
        server_ms: i64,
    },
    Error {
        message: String,
    },
    RoomClosed {
        code: String,
        reason: String,
    },
}
