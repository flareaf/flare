//! Device management outcomes are presentation only: opaque ids, no leaf
//! keys or signatures (ARCHITECTURE.md D5; docs/guidelines/app.md F3/F6).

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoveDevice {
    Removing,
    Removed,
    ThisDevice,
    NotFound,
    Unreachable,
    RateLimited,
    Refused,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RelinkDevice {
    Pending,
    Linked,
    NotFound,
    ThisDevice,
    Removed,
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EraseDevice {
    Done,
    Locked,
    Failed,
}

/// Start over during setup: erases only an account the cell has not
/// confirmed, checked under the publication lock (app.md F3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StartOver {
    Done,
    /// A publish finished first: the account is ready and stays.
    Published,
    Locked,
    Failed,
}
