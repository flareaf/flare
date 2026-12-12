//! Contact and safety-number results use opaque ids (docs/guidelines/app.md
//! F3, F6; docs/guidelines/envelopes.md E3; wireframes 3.6–3.8).

use serde::Serialize;

use super::Qr;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub id: String,
    pub name: Option<String>,
    pub chat_id: Option<String>,
    /// Their reach token is held: they can be added to a group.
    pub reachable: bool,
    pub blocked: bool,
    pub verification: Verification,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_handle: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Contacts {
    Ok { contacts: Vec<Contact> },
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ContactResult {
    Ok { contact: Contact },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[allow(
    clippy::large_enum_variant,
    reason = "One card is returned at a time; keep its contact inline."
)]
pub enum ContactDetails {
    Ok {
        contact: Contact,
        /// A display handle may be a requester's claim, not directory proof.
        handle: Option<String>,
        /// Unix seconds of the verification that currently applies.
        verified_at: Option<u64>,
        /// Unix milliseconds of the earliest non-system direct message.
        talked_since: Option<u64>,
        groups_in_common: Vec<String>,
        moved_handle: Option<String>,
    },
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ContactChange {
    Done,
    NotFound,
    Unreachable,
    RateLimited,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    Unverified,
    Verified,
    Automatic,
    Changed,
}

impl Verification {
    pub(crate) fn for_contact(manual: bool, automatic: bool, changed: bool) -> Self {
        if changed {
            Self::Changed
        } else if manual {
            Self::Verified
        } else if automatic {
            Self::Automatic
        } else {
            Self::Unverified
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SafetyNumberResult {
    Ok { safety: SafetyNumber },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SafetyNumber {
    pub contact_id: String,
    pub name: Option<String>,
    pub groups: Vec<String>,
    pub qr: Qr,
    pub verification: Verification,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MarkVerified {
    Verified,
    Unverified,
    Mismatch,
    NotFound,
    Failed,
}
