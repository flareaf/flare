//! Message content: one account's devices (ARCHITECTURE.md §4, D12;
//! docs/guidelines/envelopes.md E1; roadmap decisions 17, 26). Schemas only.

use std::collections::BTreeMap;

use serde::Serialize;
use utoipa::ToSchema;

/// Between one account's own devices: a device or agent was added, or an
/// agent was revoked. Decided (D12). Drawn as wireframe 6.5.
#[derive(Serialize, ToSchema)]
pub struct AccountNotice {
    /// `device_linked`, `agent_paired` or `agent_revoked`.
    pub event: String,
    /// The device or agent's name, as its approver named it.
    pub name: String,
    /// The device that approved it.
    pub approved_on: String,
    /// The linked device's server id, so "This isn't mine" can remove it.
    /// For an agent event this is the agent's server id.
    pub device_id: Option<String>,
    /// The agent's key, base64url, set for `agent_paired` and
    /// `agent_revoked` to map the server id to the key. On revocation,
    /// each device marks the key revoked and removes the agent from its chats.
    pub agent_key: Option<String>,
    /// The exact signed private card, base64url, for the sponsor's devices.
    pub agent_card: Option<String>,
    /// The matching public credential envelope, base64url, for renewal.
    pub agent_credential: Option<String>,
}

/// Between one account's own devices: "delete from my devices" (wireframe
/// 2.5). Decided (D5: devices are peers).
#[derive(Serialize, ToSchema)]
pub struct DeleteForMe {
    pub targets: Vec<String>,
}

/// Between one account's own devices: only what changed in shared state.
#[derive(Serialize, ToSchema)]
pub struct Sync {
    /// Admission snapshots only fill missing contact names.
    #[serde(default)]
    pub baseline: bool,
    #[serde(default)]
    pub settings: BTreeMap<String, SyncSetting>,
    #[serde(default)]
    pub blocks: Vec<SyncBlock>,
    #[serde(default)]
    pub reads: Vec<SyncRead>,
    #[serde(default)]
    pub contacts: Vec<SyncContact>,
    /// Optional base64url SHA-256 of the accepted sealed link offer. The
    /// newly admitted device sends it through the account's own MLS group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = String)]
    pub link_receipt: Option<String>,
    /// Own-account handle take/free acts for a sibling's independent log replay.
    #[serde(default)]
    pub handle_acts: Vec<HandleActFrame>,
    /// A contact's proved handle state, shared only with authenticated siblings.
    #[serde(default)]
    pub handle_proofs: Vec<ContactHandleFrame>,
}

/// An authenticated device's account action and the baseline before it.
#[derive(Serialize, ToSchema)]
pub struct HandleActFrame {
    pub seq: u64,
    pub handle: String,
    pub kind: HandleActKind,
    pub slot: [u8; 32],
    pub from: u64,
    /// Unix seconds.
    pub at: u64,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HandleActKind {
    Take,
    Free,
}

#[derive(Serialize, ToSchema)]
pub struct ContactHandleFrame {
    pub identity: [u8; 32],
    pub proof: ContactHandleProof,
}

#[derive(Serialize, ToSchema)]
pub struct ContactHandleProof {
    pub handle: String,
    pub slot: [u8; 32],
    pub index: u64,
    /// Unix seconds.
    pub at: u64,
    pub status: ContactHandleStatus,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContactHandleStatus {
    Same,
    Moved { key: [u8; 32] },
    Freed,
}

/// A setting keeps its authenticated origin when another device seeds it.
#[derive(Serialize, ToSchema)]
pub struct SyncSetting {
    pub value: String,
    /// Unix milliseconds; equal stamps are ordered by the verified writer key.
    pub at: u64,
    /// The original own device's signed credential envelope, base64url.
    pub credential: String,
    /// Base64url Ed25519 signature over the E1 own-setting bytes.
    pub signature: String,
}

/// A contact's block state.
#[derive(Serialize, ToSchema)]
pub struct SyncBlock {
    /// The contact's identity key, base64url.
    pub identity_key: String,
    pub blocked: bool,
    /// The account's outgoing grant generation, not a received token version.
    /// Omission (zero) asks for a device-authenticated read without claiming a version.
    #[serde(default)]
    pub grant_generation: u64,
}

/// The account's read position in one group.
#[derive(Serialize, ToSchema)]
pub struct SyncRead {
    pub group_id: String,
    pub message_id: String,
}

/// One contact's presentation and received reach, shared inside MLS. The
/// cell's grant authority and a device's manual verification do not travel.
#[derive(Serialize, ToSchema)]
pub struct SyncContact {
    /// The contact's identity key, base64url.
    pub identity_key: String,
    /// The name this account gave the contact.
    #[serde(default)]
    pub name: Option<String>,
    /// Presentation from a connection request. It is not key-log proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle_hint: Option<String>,
    /// The contact's `reach` token for this account, as text.
    #[serde(default)]
    pub reach_for_me: Option<String>,
    /// Only a newer generation can replace a held grant.
    #[serde(default)]
    pub reach_generation: u64,
    /// A hint to re-read the slot from the cell, never grant authority.
    #[serde(default)]
    pub removed: bool,
    /// Adopt removal only for a revoked slot read from the cell at this generation.
    /// Omission (zero) asks for a device-authenticated read without claiming a version.
    #[serde(default)]
    pub grant_generation: u64,
}

/// History for a newly linked device after 24 hours or on request
/// (wireframe question 11).
#[derive(Serialize, ToSchema)]
pub struct History {
    /// The intended device's server id.
    pub device: String,
    pub blob: HistoryBlob,
}

/// An encrypted history export.
#[derive(Serialize, ToSchema)]
pub struct HistoryBlob {
    pub blob_id: String,
    /// A base64url HPKE key seal to the X25519 key converted from the intended
    /// device's authenticated Ed25519 leaf. E1 in docs/guidelines/envelopes.md
    /// defines the suite and the device and archive fields it binds.
    pub sealed_key: String,
    /// Base64url SHA-256 of the encrypted blob, checked after download.
    pub digest: String,
    /// Bytes, before encryption.
    pub size: u64,
}

/// A receipt inside the own group, authenticated as the intended recipient.
#[derive(Serialize, ToSchema)]
pub struct HistoryReceipt {
    /// `History.blob.blob_id`, durably recorded by the intended device.
    pub blob_id: String,
    /// True if the blob expired before the device could fetch it. This asks
    /// an eligible older device for a fresh archive.
    pub expired: bool,
}
