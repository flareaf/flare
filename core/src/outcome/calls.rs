//! Native-only call results (app.md F2–F4; delivery.md D14). The relay
//! credential is short-lived, not a media key. Do not derive Debug here.

use serde::{Deserialize, Serialize};

use crate::content::CallStep;

#[derive(Clone, Serialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallDirection {
    Out,
    In,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStateView {
    RingingOut,
    RingingIn,
    Connecting,
    Active,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    HungUp,
    Declined,
    Busy,
    Missed,
    AnsweredElsewhere,
    Failed,
    Unreachable,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallView {
    pub call_id: String,
    pub chat_id: String,
    pub direction: CallDirection,
    pub video: bool,
    pub state: CallStateView,
    pub reason: Option<EndReason>,
    pub connected_at: Option<u64>,
    pub ice_servers: Vec<IceServer>,
    pub ice_rev: u32,
}

#[derive(Serialize)]
pub struct SignalView {
    pub step: CallStep,
    pub payload: Option<String>,
}

#[derive(Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StartCall {
    Ok {
        call_id: String,
        ice_servers: Vec<IceServer>,
    },
    Busy,
    NotFound,
    NotAllowed,
    CallsOff,
    NotSetUp,
    Unreachable,
    RateLimited {
        retry_after: Option<u64>,
    },
    Failed,
}

#[derive(Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AnswerCall {
    Ok {
        ice_servers: Vec<IceServer>,
        offer: String,
    },
    Gone,
    NotSetUp,
    Unreachable,
    RateLimited {
        retry_after: Option<u64>,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CallSignalSent {
    Queued,
    Gone,
    Invalid,
    Failed,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CallStateResult {
    Ok {
        call: CallView,
        signals: Vec<SignalView>,
    },
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EndCall {
    Ended,
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MarkCall {
    Ok,
    Gone,
}

#[derive(Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ActiveCall {
    Ok { call_id: Option<String> },
}

#[derive(Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum TurnOutcome {
    Ok {
        ice_servers: Vec<IceServer>,
        ttl: u32,
    },
    NotSetUp,
    NotAllowed,
    Unreachable,
    RateLimited {
        retry_after: Option<u64>,
    },
    Failed,
}
