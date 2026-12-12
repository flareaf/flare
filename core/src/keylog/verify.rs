//! Head, first-leaf pin and name-bound log proofs (docs/guidelines/keys.md K5, K6).

use ed25519_dalek::{Signature, VerifyingKey};
use flare_vrf::{PROOF_LEN, PublicKey};
use hkdf::Hkdf;
use sha2::Sha256;

use super::leaf::{self, Leaf};
use super::tree::{self, Hash, MAX_CONSISTENCY, MAX_INCLUSION};
use super::{HandleRecord, LeavesPage, LogHead, LogProof, Taken, bytes};
use crate::clock::rfc3339;

const HOUR: u64 = 3600;
const HEAD_LABEL: &[u8; 18] = b"flare log head v1\0";
const OPENING_LABEL: &[u8] = b"flare kt opening v2\0";

pub(super) fn head_message(size: u64, root: &Hash, as_of: u64) -> [u8; 66] {
    let mut message = [0; 66];
    message[..18].copy_from_slice(HEAD_LABEL);
    message[18..26].copy_from_slice(&size.to_be_bytes());
    message[26..58].copy_from_slice(root);
    message[58..].copy_from_slice(&as_of.to_be_bytes());
    message
}

pub(crate) fn opening(identity_seed: &[u8; 32], handle: &str) -> Option<Hash> {
    let mut opening = [0; 32];
    Hkdf::<Sha256>::new(None, identity_seed)
        .expand_multi_info(&[OPENING_LABEL, handle.as_bytes()], &mut opening)
        .ok()?;
    Some(opening)
}

#[derive(Clone, Copy)]
pub(super) struct TrustedHead {
    pub size: u64,
    pub root: Hash,
}

impl TrustedHead {
    fn extends(self, first: Self, path: &[String]) -> Option<Self> {
        if self.size < first.size || path.len() > MAX_CONSISTENCY {
            return None;
        }
        let mut hashes = [[0; 32]; MAX_CONSISTENCY];
        for (hash, text) in hashes.iter_mut().zip(path) {
            *hash = bytes(text)?;
        }
        tree::verify_consistency(
            first.size,
            self.size,
            &first.root,
            &self.root,
            &hashes[..path.len()],
        )
        .then_some(self)
    }

    /// Applies to page heads: continuity for growing heads is checked by
    /// rebuilding their roots from the retained frontier, not by this check.
    pub(super) fn not_before(self, first: Self) -> bool {
        self.size > first.size || (self.size == first.size && self.root == first.root)
    }
}

pub(crate) struct Binding {
    pub identity_key: Hash,
    pub slot: Hash,
    pub index: u64,
}

pub(crate) struct Trust {
    cell: VerifyingKey,
    vrf: PublicKey,
}

impl Trust {
    pub(crate) fn new(cell: VerifyingKey, vrf: PublicKey) -> Self {
        Self { cell, vrf }
    }

    /// An old checkpoint can be an anchor forever; only incoming heads
    /// need a fresh timestamp. Neither operation trusts an unsigned key.
    pub(super) fn historical(&self, head: &LogHead) -> Option<(TrustedHead, u64)> {
        if head.size == 0 || bytes::<32>(&head.vrf_key)? != self.vrf.to_bytes() {
            return None;
        }
        let root = bytes(&head.root)?;
        let as_of = rfc3339(&head.as_of)?;
        let signature = Signature::from_bytes(&bytes(&head.signature)?);
        self.cell
            .verify_strict(&head_message(head.size, &root, as_of), &signature)
            .ok()?;
        Some((
            TrustedHead {
                size: head.size,
                root,
            },
            as_of,
        ))
    }

    pub(super) fn signed(&self, head: &LogHead, now: u64) -> Option<TrustedHead> {
        let (head, as_of) = self.historical(head)?;
        (as_of.abs_diff(now) <= HOUR).then_some(head)
    }

    pub(super) fn against(
        &self,
        head: &LogHead,
        anchor: &LogHead,
        now: u64,
    ) -> Option<TrustedHead> {
        let (first, _) = self.historical(anchor)?;
        self.signed(head, now)?.extends(first, &head.consistency)
    }

    pub(crate) fn verify_head(&self, head: &LogHead, anchor: &LogHead, now: u64) -> Option<()> {
        self.against(head, anchor, now).map(|_| ())
    }

    pub(crate) fn taken_slot(&self, taken: &Taken, handle: &str) -> Option<Hash> {
        let slot = self.slot(&leaf::handle_input(handle), &taken.vrf_proof)?;
        (bytes::<32>(&taken.slot)? == slot).then_some(slot)
    }

    pub(crate) fn verify_lookup(
        &self,
        record: &HandleRecord,
        asked: &str,
        anchor: &LogHead,
        now: u64,
    ) -> Option<Binding> {
        if record.handle != asked {
            return None;
        }
        let identity_key = bytes(&record.identity_key)?;
        let input = leaf::handle_input(asked);
        let head = self.against(&record.log_proof.head, anchor, now)?;
        let slot = self.proof(
            &record.log_proof,
            &input,
            leaf::BINDING,
            &identity_key,
            head,
        )?;
        Some(Binding {
            identity_key,
            slot,
            index: record.log_proof.index,
        })
    }

    pub(crate) fn verify_account(
        &self,
        proof: &LogProof,
        identity_key: Hash,
        anchor: &LogHead,
        now: u64,
    ) -> Option<()> {
        let head = self.against(&proof.head, anchor, now)?;
        self.proof(
            proof,
            &leaf::account_input(&identity_key),
            leaf::ACCOUNT,
            &identity_key,
            head,
        )
        .map(|_| ())
    }

    fn proof(
        &self,
        proof: &LogProof,
        input: &[u8],
        kind: u8,
        key: &Hash,
        head: TrustedHead,
    ) -> Option<Hash> {
        if proof.index == 0 || proof.index >= head.size || proof.inclusion.len() > MAX_INCLUSION {
            return None;
        }
        let slot = self.slot(input, &proof.vrf_proof)?;
        let leaf = Leaf {
            kind,
            slot,
            commitment: leaf::commitment(&bytes(&proof.opening)?, key),
        };
        let mut hashes = [[0; 32]; MAX_INCLUSION];
        for (hash, text) in hashes.iter_mut().zip(&proof.inclusion) {
            *hash = bytes(text)?;
        }
        tree::verify_inclusion(
            proof.index,
            head.size,
            &leaf.hash(),
            &hashes[..proof.inclusion.len()],
            &head.root,
        )
        .then_some(slot)
    }

    fn slot(&self, input: &[u8], proof: &str) -> Option<Hash> {
        self.vrf
            .verify(input, &bytes::<PROOF_LEN>(proof)?)
            .map(|output| leaf::slot_of(&output))
    }
}

/// Pin the kind-4 leaf at slot zero, using only the directory signing key
/// and a signed consistency proof from the one-leaf tree to a settled head.
pub(crate) fn pin(
    cell: &VerifyingKey,
    page: &LeavesPage,
    head: &LogHead,
    now: u64,
) -> Option<PublicKey> {
    let [wire] = page.leaves.as_slice() else {
        return None;
    };
    if page.start != 0 || !page.frontier.is_empty() || !page.head.consistency.is_empty() {
        return None;
    }
    let wire = bytes(wire)?;
    let leaf = Leaf::from_wire(&wire)?;
    if leaf.kind != leaf::KEY || leaf.slot != [0; 32] {
        return None;
    }
    let vrf = PublicKey::from_bytes(&leaf.commitment)?;
    let trust = Trust::new(*cell, vrf);
    let preview = trust.signed(&page.head, now)?;
    let checked = trust.signed(head, now)?;
    if !checked.not_before(preview) {
        return None;
    }
    let first = TrustedHead {
        size: 1,
        root: Leaf::hash_wire(&wire),
    };
    if !preview.not_before(first) {
        return None;
    }
    checked.extends(first, &head.consistency)?;
    Some(trust.vrf)
}
