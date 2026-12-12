//! A v2 leaf and the bytes it is made of (docs/guidelines/keys.md K5; contracts/key_log.json).
//!
//! A leaf names no handle and no key: its slot is the first 32 bytes of the
//! VRF output of its name, and its commitment hides the identity key behind
//! an opening. Its index, its position in the log, is not part of it.

use sha2::{Digest, Sha256};

use super::tree::{self, Hash};

/// What a leaf's data starts with.
pub const LEAF_LABEL: &[u8] = b"flare log leaf v2\0";
/// What the VRF input of a handle starts with.
pub const HANDLE_LABEL: &[u8] = b"flare kt handle v2\0";
/// What the VRF input of an account starts with.
pub const ACCOUNT_LABEL: &[u8] = b"flare kt account v2\0";
/// What a binding's, and an account's, commitment hashes first.
pub const COMMITMENT_LABEL: &[u8] = b"flare kt commitment v2\0";
/// What the commitment of a tombstone the account asked for hashes first.
pub const TOMBSTONE_LABEL: &[u8] = b"flare kt tombstone v2\0";

/// Bytes in a leaf's data.
pub const DATA_LEN: usize = 83;
/// Bytes in a leaf on the wire: its data less the label.
pub const WIRE_LEN: usize = 65;

/// What a leaf records.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Account = 1,
    Binding = 2,
    Tombstone = 3,
    /// The directory's VRF public key: the log's first leaf.
    Key = 4,
}

impl Kind {
    pub fn from_u8(byte: u8) -> Option<Kind> {
        match byte {
            1 => Some(Kind::Account),
            2 => Some(Kind::Binding),
            3 => Some(Kind::Tombstone),
            4 => Some(Kind::Key),
            _ => None,
        }
    }
}

/// One leaf, with what opens it where the log keeps that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaf {
    pub kind: Kind,
    pub slot: [u8; 32],
    pub commitment: [u8; 32],
    /// None for the key leaf and a tombstone the server made on its own.
    pub opening: Option<[u8; 32]>,
    pub identity_key: Option<[u8; 32]>,
}

impl Leaf {
    /// The key leaf: 32 zero bytes, then the VRF public key.
    pub fn key(public: &[u8; 32]) -> Leaf {
        Leaf {
            kind: Kind::Key,
            slot: [0; 32],
            commitment: *public,
            opening: None,
            identity_key: None,
        }
    }

    pub fn account(slot: [u8; 32], opening: [u8; 32], identity_key: [u8; 32]) -> Leaf {
        Leaf::opened(Kind::Account, slot, opening, identity_key)
    }

    pub fn binding(slot: [u8; 32], opening: [u8; 32], identity_key: [u8; 32]) -> Leaf {
        Leaf::opened(Kind::Binding, slot, opening, identity_key)
    }

    /// The tombstone the account asked for, with its binding's opening.
    pub fn tombstone(slot: [u8; 32], opening: [u8; 32], identity_key: [u8; 32]) -> Leaf {
        Leaf::opened(Kind::Tombstone, slot, opening, identity_key)
    }

    fn opened(kind: Kind, slot: [u8; 32], opening: [u8; 32], identity_key: [u8; 32]) -> Leaf {
        let commitment = match kind {
            Kind::Tombstone => tombstone_commitment(&opening, &identity_key),
            _ => commitment(&opening, &identity_key),
        };
        Leaf {
            kind,
            slot,
            commitment,
            opening: Some(opening),
            identity_key: Some(identity_key),
        }
    }

    /// The label, the kind, the slot and the commitment.
    pub fn data(&self) -> [u8; DATA_LEN] {
        let mut data = [0u8; DATA_LEN];
        let (label, wire) = data.split_at_mut(LEAF_LABEL.len());
        label.copy_from_slice(LEAF_LABEL);
        wire.copy_from_slice(&self.wire());
        data
    }

    /// The kind, the slot and the commitment: what a page of leaves holds.
    pub fn wire(&self) -> [u8; WIRE_LEN] {
        wire(self.kind as u8, &self.slot, &self.commitment)
    }

    /// RFC 6962's leaf hash of `data`.
    pub fn hash(&self) -> Hash {
        tree::leaf_hash(&self.data())
    }
}

/// A leaf's wire bytes: its kind, its slot and its commitment.
pub fn wire(kind: u8, slot: &[u8; 32], commitment: &[u8; 32]) -> [u8; WIRE_LEN] {
    let mut wire = [0u8; WIRE_LEN];
    wire[0] = kind;
    wire[1..33].copy_from_slice(slot);
    wire[33..].copy_from_slice(commitment);
    wire
}

fn labelled(label: &[u8], opening: &[u8; 32], identity_key: &[u8; 32]) -> [u8; 32] {
    Sha256::new()
        .chain_update(label)
        .chain_update(opening)
        .chain_update(identity_key)
        .finalize()
        .into()
}

/// A binding's, or an account's, commitment to `identity_key`.
pub fn commitment(opening: &[u8; 32], identity_key: &[u8; 32]) -> [u8; 32] {
    labelled(COMMITMENT_LABEL, opening, identity_key)
}

/// The commitment of a tombstone the account asked for.
pub fn tombstone_commitment(opening: &[u8; 32], identity_key: &[u8; 32]) -> [u8; 32] {
    labelled(TOMBSTONE_LABEL, opening, identity_key)
}

/// The VRF input of a handle.
pub fn handle_input(handle: &str) -> Vec<u8> {
    [HANDLE_LABEL, handle.as_bytes()].concat()
}

/// The VRF input of an account.
pub fn account_input(identity_key: &[u8; 32]) -> Vec<u8> {
    [ACCOUNT_LABEL, identity_key].concat()
}

/// A leaf's slot: the first 32 bytes of the VRF output.
pub fn slot_of(output: &[u8; 64]) -> [u8; 32] {
    let mut slot = [0u8; 32];
    slot.copy_from_slice(&output[..32]);
    slot
}
