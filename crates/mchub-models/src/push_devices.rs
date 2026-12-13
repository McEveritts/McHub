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
