//! Canonical key-log leaf bytes and commitments (docs/guidelines/keys.md K5;
//! contracts/key_log.json).

use sha2::{Digest, Sha256};

use super::tree::{self, Hash};

const LEAF_LABEL: &[u8; 18] = b"flare log leaf v2\0";
const HANDLE_LABEL: &[u8] = b"flare kt handle v2\0";
const ACCOUNT_LABEL: &[u8] = b"flare kt account v2\0";
const COMMITMENT_LABEL: &[u8] = b"flare kt commitment v2\0";
const TOMBSTONE_LABEL: &[u8] = b"flare kt tombstone v2\0";

pub(super) const WIRE_LEN: usize = 65;
const DATA_LEN: usize = LEAF_LABEL.len() + WIRE_LEN;

pub(super) const ACCOUNT: u8 = 1;
pub(super) const BINDING: u8 = 2;
pub(super) const TOMBSTONE: u8 = 3;
pub(super) const KEY: u8 = 4;

pub(super) struct Leaf {
    pub kind: u8,
    pub slot: Hash,
    pub commitment: Hash,
}

impl Leaf {
    /// Retain the exact kind byte, including kinds a newer directory adds.
    pub fn from_wire(wire: &[u8; WIRE_LEN]) -> Option<Self> {
        Some(Self {
            kind: wire[0],
            slot: wire[1..33].try_into().ok()?,
            commitment: wire[33..].try_into().ok()?,
        })
    }

    pub fn data(wire: &[u8; WIRE_LEN]) -> [u8; DATA_LEN] {
        let mut data = [0; DATA_LEN];
        let (label, contents) = data.split_at_mut(LEAF_LABEL.len());
        label.copy_from_slice(LEAF_LABEL);
        contents.copy_from_slice(wire);
        data
    }

    pub fn wire(&self) -> [u8; WIRE_LEN] {
        let mut wire = [0; WIRE_LEN];
        wire[0] = self.kind;
        wire[1..33].copy_from_slice(&self.slot);
        wire[33..].copy_from_slice(&self.commitment);
        wire
    }

    pub fn hash_wire(wire: &[u8; WIRE_LEN]) -> Hash {
        tree::leaf_hash(&Self::data(wire))
    }

    pub fn hash(&self) -> Hash {
        Self::hash_wire(&self.wire())
    }
}

fn labelled(label: &[u8], opening: &Hash, identity_key: &Hash) -> Hash {
    Sha256::new()
        .chain_update(label)
        .chain_update(opening)
        .chain_update(identity_key)
        .finalize()
        .into()
}

pub(super) fn commitment(opening: &Hash, identity_key: &Hash) -> Hash {
    labelled(COMMITMENT_LABEL, opening, identity_key)
}

pub(super) fn tombstone_commitment(opening: &Hash, identity_key: &Hash) -> Hash {
    labelled(TOMBSTONE_LABEL, opening, identity_key)
}

pub(super) fn handle_input(handle: &str) -> Vec<u8> {
    [HANDLE_LABEL, handle.as_bytes()].concat()
}

pub(super) fn account_input(identity_key: &Hash) -> Vec<u8> {
    [ACCOUNT_LABEL, identity_key].concat()
}

pub(super) fn slot_of(output: &[u8; 64]) -> Hash {
    let mut slot = [0; 32];
    slot.copy_from_slice(&output[..32]);
    slot
}
