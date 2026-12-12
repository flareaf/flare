//! What the one-copy nudge reads: counts, booleans and a time, never a
//! name, text or id (docs/guidelines/app.md F2, F6; envelopes.md E1, E2).

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Copies {
    Ok {
        /// Devices in the account's own group; 1 before it exists; `None`
        /// when this device holds the group's id but not the group (a linked
        /// device before its first Welcome, or one since removed).
        devices: Option<u32>,
        /// A person or group chat with a message each way.
        mutual_reply: bool,
        /// Distinct UTC days with a message in a person or group chat.
        active_days: u32,
        agent_paired: bool,
        dismissals: u32,
        /// Unix milliseconds of the last dismissal.
        dismissed_at: Option<u64>,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DismissNudge {
    Ok,
    Failed,
}
