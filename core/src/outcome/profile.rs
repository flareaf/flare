//! Profile presentation without identity material or proofs
//! (docs/guidelines/app.md F3, F6; docs/guidelines/envelopes.md E3).

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProfileResult {
    Ok {
        name: String,
        handle: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        photo_stamp: Option<String>,
    },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SetProfile {
    Saved,
    InvalidName,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckHandle {
    Free,
    Taken,
    Invalid,
    Unreachable,
    Failed,
}
