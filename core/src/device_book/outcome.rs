//! Device-list presentation, without credentials or leaf keys
//! (docs/guidelines/app.md F3; docs/guidelines/envelopes.md E3).

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub device_id: String,
    /// Cleaned name learned locally, or `None` when the UI needs a label.
    pub name: Option<String>,
    pub this_device: bool,
    /// Unix seconds of the last mailbox activity the cell observed.
    /// This is display data, not evidence of MLS leaf activity.
    pub last_seen_at: Option<u64>,
    pub quiet: bool,
    pub removing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Devices {
    Ok { devices: Vec<DeviceSummary> },
    Unreachable,
    RateLimited,
    Refused,
    Failed,
}
