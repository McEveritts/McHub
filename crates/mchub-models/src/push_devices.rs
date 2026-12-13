//! Shared DTOs for Web Push Device Management and Account Export push-device parity.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PushDeviceSummary {
    pub id: String,
    pub device_label: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    #[serde(default)]
    pub is_current: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PushDevicesResponse {
    pub enabled: bool,
    pub devices: Vec<PushDeviceSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RevokePushDeviceResponse {
    pub ok: bool,
    pub revoked_id: String,
    pub remaining_count: usize,
}

/// Top-level GDPR account export envelope preserving full backward compatibility with
/// [`crate::AccountExport`] while surfacing sanitized registered Web Push devices.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountExportEnvelope {
    #[serde(flatten)]
    pub base: crate::AccountExport,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web_push_devices: Vec<PushDeviceSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_export() -> crate::AccountExport {
        crate::AccountExport {
            schema_version: 1,
            exported_at: "2026-01-01T00:00:00Z".to_string(),
            profile: crate::AccountExportProfile {
                id: "user-1".to_string(),
                username: "alex".to_string(),
                display_name: "Alex".to_string(),
                is_admin: false,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            },
            sessions: Vec::new(),
            devices: Vec::new(),
            workspace_state: crate::UserWorkspaceState::default(),
            drafts: Vec::new(),
            chat_messages: Vec::new(),
            chat_reactions: Vec::new(),
            reported_issues: Vec::new(),
            issue_comments: Vec::new(),
            issue_votes: Vec::new(),
            notifications: Vec::new(),
            notification_prefs: crate::NotificationPrefs::default(),
        }
    }

    #[test]
    fn account_export_envelope_omits_empty_web_push_devices_and_is_backward_compatible() {
        let envelope = AccountExportEnvelope {
            base: sample_export(),
            web_push_devices: Vec::new(),
        };
        let json = serde_json::to_string(&envelope).expect("serialize empty envelope");
        assert!(!json.contains("web_push_devices"));

        let as_base: crate::AccountExport =
            serde_json::from_str(&json).expect("deserialize legacy AccountExport");
        assert_eq!(as_base, envelope.base);

        let round_trip: AccountExportEnvelope =
            serde_json::from_str(&json).expect("deserialize AccountExportEnvelope");
        assert_eq!(round_trip, envelope);
    }

    #[test]
    fn account_export_envelope_serializes_top_level_web_push_devices() {
        let device = PushDeviceSummary {
            id: "sub-1".to_string(),
            device_label: "Firefox on Linux".to_string(),
            created_at: "2026-01-02T10:00:00Z".to_string(),
            last_used_at: Some("2026-01-03T12:00:00Z".to_string()),
            is_current: false,
        };
        let envelope = AccountExportEnvelope {
            base: sample_export(),
            web_push_devices: vec![device.clone()],
        };
        let val = serde_json::to_value(&envelope).expect("serialize populated envelope");
        assert_eq!(val["profile"]["username"], "alex");
        assert_eq!(val["web_push_devices"][0]["id"], "sub-1");
        assert_eq!(
            val["web_push_devices"][0]["device_label"],
            "Firefox on Linux"
        );

        // Legacy AccountExport parsers still succeed when web_push_devices is present.
        let as_base: crate::AccountExport =
            serde_json::from_value(val.clone()).expect("legacy AccountExport parses envelope");
        assert_eq!(as_base, envelope.base);

        let round_trip: AccountExportEnvelope =
            serde_json::from_value(val).expect("envelope round-trip");
        assert_eq!(round_trip.web_push_devices, vec![device]);
    }
}
