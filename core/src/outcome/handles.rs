//! Handle presentation, without a directory key, slot or proof (K5–K7;
//! ARCHITECTURE.md D11; docs/guidelines/app.md F3).

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MyHandle {
    None,
    Held { handle: String },
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TakeHandle {
    Taken { handle: String },
    Unavailable,
    Invalid,
    RateLimited,
    Unreachable,
    Unverified,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DropHandle {
    Dropped,
    NoHandle,
    RateLimited,
    Unreachable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LookupHandle {
    Found {
        handle: String,
        contact_id: Option<String>,
    },
    NotFound,
    Unverified,
    Invalid,
    RateLimited,
    Unreachable,
    Failed,
}
