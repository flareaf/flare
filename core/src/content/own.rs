//! Content between authenticated devices of one account (ARCHITECTURE.md
//! D5, D12; docs/guidelines/envelopes.md E1 and E4).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountNotice {
    pub event: String,
    pub name: String,
    pub approved_on: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_card: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_credential: Option<String>,
}

impl AccountNotice {
    pub(crate) fn device_linked(
        name: String,
        approved_on: String,
        device_id: Option<String>,
    ) -> Self {
        Self {
            event: "device_linked".into(),
            name,
            approved_on,
            device_id,
            agent_key: None,
            agent_card: None,
            agent_credential: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync {
    /// Contact names in an admission snapshot only fill missing names.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub baseline: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, SyncSetting>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<SyncBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<SyncRead>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contacts: Vec<SyncContact>,
    /// Digest of the accepted sealed link offer, sent by its joining leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_receipt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handle_acts: Vec<super::HandleActFrame>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handle_proofs: Vec<super::ContactHandleFrame>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSetting {
    pub value: String,
    pub at: u64,
    /// Credential and signature of the original writer, even in a seed.
    pub credential: String,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBlock {
    pub identity_key: String,
    pub blocked: bool,
    /// This account's slot generation; zero requests a conservative check.
    #[serde(default)]
    pub grant_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRead {
    pub group_id: String,
    pub message_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncContact {
    pub identity_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Unverified presentation received or retained during first contact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle_hint: Option<String>,
    /// A grant received from this person, never one minted for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach_for_me: Option<String>,
    #[serde(default)]
    pub reach_generation: u64,
    /// This account's slot generation, independent of the received token.
    #[serde(default)]
    pub grant_generation: u64,
    /// Only a revoked slot at `grant_generation` confirms this removal.
    #[serde(default)]
    pub removed: bool,
}
