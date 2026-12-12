//! Handle evidence shared by authenticated devices in their own encrypted
//! group (keys.md K5–K7; envelopes.md E2; ARCHITECTURE.md D11–D12).

use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactHandleFrame {
    pub identity: [u8; 32],
    pub proof: ContactHandleProof,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandleActKind {
    Take,
    Free,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandleActFrame {
    pub seq: u64,
    pub handle: String,
    pub kind: HandleActKind,
    pub slot: [u8; 32],
    pub from: u64,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactHandleProof {
    pub handle: String,
    pub slot: [u8; 32],
    pub index: u64,
    pub at: u64,
    pub status: ContactHandleStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContactHandleStatus {
    Same,
    Moved { key: [u8; 32] },
    Freed,
}
