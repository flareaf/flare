//! Local device-link presentation, never the offer, identity seed or a
//! received window capability (D12; app.md F2, F3 and envelopes.md E3).

use serde::Serialize;

use super::{DeviceOs, Me, Qr};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum OpenLink {
    Open {
        attempt_id: String,
        link: String,
        qr: Qr,
        expires_at: u64,
    },
    InvalidName,
    Locked,
    AlreadyRegistered,
    Busy,
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LinkOffer {
    Idle,
    Waiting {
        attempt_id: String,
        expires_at: u64,
    },
    Offered {
        attempt_id: String,
        account_name: String,
        server: String,
        approved_on: String,
        comparison: String,
    },
    Expired,
    ForeignServer,
    Busy,
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LinkInspection {
    Device {
        name: String,
        os: DeviceOs,
        asked_seconds: u64,
    },
    Taken,
    Expired,
    Invalid,
    ForeignServer,
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum OfferLink {
    Offered { comparison: String },
    AlreadyOffered,
    Expired,
    Invalid,
    ForeignServer,
    ReachNotReady,
    Busy,
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ConfirmLink {
    Linked { me: Me },
    Invalid,
    ComparisonMismatch,
    Expired,
    Locked,
    AlreadyRegistered,
    Busy,
    Unreachable,
    RateLimited,
    Refused,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CancelLink {
    Done,
    NotFound,
    AlreadyConfirmed,
}
