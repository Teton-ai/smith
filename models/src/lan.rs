use serde::{Deserialize, Serialize};
use sqlx::types::chrono::{DateTime, Utc};
use utoipa::ToSchema;

/// Devices whose default gateway has the same MAC and whose address is in the same subnet.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct Lan {
    pub id: i32,
    /// Stable identifier derived from `gateway_mac` and `network`.
    pub key: String,
    /// Whether devices on the LAN can connect to each other, from its latest round:
    /// `unknown`, `open`, `closed`, or `mixed` (some pairs can, some can't).
    pub status: String,
    /// Subnet in CIDR notation, e.g. `192.168.1.0/24`.
    pub network: String,
    pub gateway_ip: String,
    pub gateway_mac: String,
    pub devices: Vec<LanDevice>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LanDevice {
    pub id: i32,
    pub serial_number: String,
    pub interface: String,
    /// Private address of the device on this LAN.
    pub address: String,
    pub public_ip: Option<String>,
    pub public_ip_name: Option<String>,
    pub last_seen: Option<DateTime<Utc>>,
    pub online: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LanListResponse {
    pub lans: Vec<Lan>,
}

/// A LAN without its members, for the fleet-wide overview.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LanSummary {
    pub id: i32,
    /// Stable identifier derived from `gateway_mac` and `network`.
    pub key: String,
    /// Whether devices on the LAN can connect to each other, from its latest round:
    /// `unknown`, `open`, `closed`, or `mixed` (some pairs can, some can't).
    pub status: String,
    /// Subnet in CIDR notation, e.g. `192.168.1.0/24`.
    pub network: String,
    pub gateway_ip: String,
    pub gateway_mac: String,
    pub device_count: i64,
    pub online_count: i64,
    /// Public IP of one of its devices, which usually all share it.
    pub public_ip: Option<String>,
    pub public_ip_name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LanSummaryListResponse {
    pub lans: Vec<LanSummary>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct LanRoundStarted {
    pub id: i32,
    /// Devices taking part: online, and on a smithd version that probes.
    pub devices: usize,
}
