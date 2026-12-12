//! Account deletion states for the host (roadmap decision 38; app.md F3, F6).

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteStep {
    RevokeAgents,
    DropHandle,
    DeleteReach,
    UnregisterPush,
    LeaveGroups,
    RemoveOtherDevices,
    RemoveThisDevice,
    Wipe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeleteAccount {
    Deleted,
    NoAccount,
    Unreachable { step: DeleteStep },
    RateLimited { step: DeleteStep },
    Failed { step: DeleteStep },
}
