//! First-contact outcomes (ARCHITECTURE.md D4; app.md F3, F6; envelopes.md E3).

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AskHandle {
    Sent,
    NoHandle,
    OwnHandle,
    NotFound,
    Unverified,
    Invalid,
    RateLimited,
    Unreachable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RequestSummary {
    pub id: String,
    pub handle: String,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Requests {
    Ok { requests: Vec<RequestSummary> },
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RequestAction {
    Started { chat_id: String },
    Existing { chat_id: String },
    Done,
    Spent,
    NotFound,
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BlockedEntry {
    pub id: String,
    pub name: Option<String>,
    pub handle: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BlockedList {
    Ok { entries: Vec<BlockedEntry> },
    Failed,
}
