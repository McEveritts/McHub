//! Shared DTOs and WebSocket protocol messages for Synchronized Watch Party (SyncPlay Rooms).

use serde::{Deserialize, Serialize};

pub const SYNCPLAY_CODE_LEN: usize = 6;
pub const SYNCPLAY_MAX_ROOMS: usize = 64;
pub const SYNCPLAY_MAX_PARTICIPANTS_PER_ROOM: usize = 32;
pub const SYNCPLAY_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const SYNCPLAY_MIN_RATE: f64 = 0.25;
pub const SYNCPLAY_MAX_RATE: f64 = 4.0;
pub const SYNCPLAY_MAX_WS_BYTES: usize = 8 * 1024;

/// Normalize and validate a 6-character unambiguous uppercase SyncPlay room code.
pub fn normalize_syncplay_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != SYNCPLAY_CODE_LEN {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.bytes().all(|b| SYNCPLAY_CODE_ALPHABET.contains(&b)) {
        Some(upper)
    } else {
        None
    }
}

/// Clamp playback rate to `[0.25, 4.0]`, falling back to `1.0` for non-finite values.
pub fn clamp_syncplay_rate(rate: f64) -> f64 {
    if rate.is_finite() {
        rate.clamp(SYNCPLAY_MIN_RATE, SYNCPLAY_MAX_RATE)
    } else {
        1.0
    }
}

/// Clamp playback position ticks so they are never negative.
pub fn clamp_syncplay_position_ticks(ticks: i64) -> i64 {
    ticks.max(0)
}

/// Project a room's authoritative playback position in Jellyfin ticks to `now_ms`.
pub fn project_syncplay_position_ticks(room: &SyncPlayRoomState, now_ms: i64) -> i64 {
    let base = clamp_syncplay_position_ticks(room.position_ticks);
    if room.is_paused || now_ms <= room.updated_at_ms {
        return base;
    }
    let elapsed_ms = now_ms.saturating_sub(room.updated_at_ms);
    let elapsed_secs = elapsed_ms as f64 / 1000.0;
    let rate = clamp_syncplay_rate(room.playback_rate);
    let delta_ticks = (elapsed_secs * rate * crate::TICKS_PER_SECOND as f64).round();
    if !delta_ticks.is_finite() || delta_ticks <= 0.0 {
        return base;
    }
    let delta = if delta_ticks >= i64::MAX as f64 {
        i64::MAX
    } else {
        delta_ticks as i64
    };
    base.saturating_add(delta)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_validates_room_codes() {
        assert_eq!(
            normalize_syncplay_code(" ab23cd "),
            Some("AB23CD".to_string())
        );
        assert_eq!(
            normalize_syncplay_code("K7M2XP"),
            Some("K7M2XP".to_string())
        );
        assert_eq!(normalize_syncplay_code("ABCDE"), None);
        assert_eq!(normalize_syncplay_code("ABCDEFG"), None);
        // Ambiguous characters 0, O, 1, I are excluded from the alphabet.
        assert_eq!(normalize_syncplay_code("ABC0EF"), None);
        assert_eq!(normalize_syncplay_code("ABCOEF"), None);
        assert_eq!(normalize_syncplay_code("ABC1EF"), None);
        assert_eq!(normalize_syncplay_code("ABCIEF"), None);
    }

    #[test]
    fn clamps_rate_and_projects_position() {
        assert_eq!(clamp_syncplay_rate(0.1), 0.25);
        assert_eq!(clamp_syncplay_rate(8.0), 4.0);
        assert_eq!(clamp_syncplay_rate(f64::NAN), 1.0);
        assert_eq!(clamp_syncplay_rate(1.5), 1.5);
        assert_eq!(clamp_syncplay_position_ticks(-500), 0);

        let playing = SyncPlayRoomState {
            code: "K7M2XP".into(),
            item_id: "movie-1".into(),
            item_title: "Test Movie".into(),
            host_user_id: "u1".into(),
            shared_controls: false,
            is_paused: false,
            position_ticks: 10 * crate::TICKS_PER_SECOND,
            playback_rate: 1.5,
            updated_at_ms: 1_000,
            revision: 1,
            participants: Vec::new(),
        };
        // +2s at 1.5x = +3s -> 13s total
        assert_eq!(
            project_syncplay_position_ticks(&playing, 3_000),
            13 * crate::TICKS_PER_SECOND
        );

        let mut paused = playing;
        paused.is_paused = true;
        assert_eq!(
            project_syncplay_position_ticks(&paused, 9_000),
            10 * crate::TICKS_PER_SECOND
        );
    }
}
