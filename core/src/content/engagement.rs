//! The engagement control bodies: a request, its answer and Done, inside
//! the encryption like every other kind (docs/guidelines/envelopes.md E1,
//! E7, E8; docs/guidelines/agents.md A9, A10).

use serde::{Deserialize, Serialize};

/// The agent asks its sponsor for an engagement, in the sponsor room only.
/// It signs nothing: the sponsor's device reviews and signs (A9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngagementRequest {
    pub request_id: String,
    pub title: String,
    pub purpose: String,
    pub opener: String,
    #[serde(default)]
    pub opener_format: Option<u8>,
    /// The identity key that alone may join, base64url.
    #[serde(default)]
    pub recipient: Option<String>,
    pub lifetime_days: u8,
    #[serde(default)]
    pub reply_without_asking: bool,
}

/// The sponsor's device built the room: its id and the link to share.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngagementReady {
    pub request_id: String,
    pub room: String,
    pub link: String,
}

/// The sponsor declined the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngagementRefused {
    pub request_id: String,
}
