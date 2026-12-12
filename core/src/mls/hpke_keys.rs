//! A peer's HPKE public key is exactly one X-Wing key before core keeps it
//! or OpenMLS seals to it (docs/guidelines/envelopes.md E4; ARCHITECTURE.md D2).

use std::io::{self, Write};

use openmls::prelude::tls_codec::Serialize;
use openmls::prelude::*;
use openmls::treesync::{EncryptionKey, ParentNode};
use openmls_traits::crypto::OpenMlsCrypto;

use super::MlsError;

/// X-Wing draft-06: ML-KEM-768's 1184 bytes then X25519's 32. libcrux-kem
/// 0.0.9 slices the first 1184 unchecked and panics on less (RUSTSEC-2026-0331).
pub(super) const XWING_PUBLIC_KEY: usize = 1184 + 32;

pub(super) fn init_key(package: &KeyPackage) -> Result<(), MlsError> {
    exact(package.hpke_init_key().as_slice().len())
}

pub(super) fn leaf(node: &LeafNode) -> Result<(), MlsError> {
    key(node.encryption_key())
}

/// The keys OpenMLS seals to when it builds a commit adding `package`.
pub(super) fn package(package: &KeyPackage) -> Result<(), MlsError> {
    init_key(package)?;
    leaf(package.leaf_node())
}

pub(super) fn parents<'a>(nodes: impl IntoIterator<Item = &'a ParentNode>) -> Result<(), MlsError> {
    nodes
        .into_iter()
        .try_for_each(|node| exact(leading_key_len(node)?))
}

/// Every key a commit from this device can seal to, but the removed leaves'.
pub(super) fn held(group: &MlsGroup, removes: &[LeafNodeIndex]) -> Result<(), MlsError> {
    let tree = group.treesync();
    for (index, node) in tree.full_leaves() {
        if !removes.contains(&index) {
            leaf(node)?;
        }
    }
    parents(tree.full_parents().map(|(_, node)| node))
}

/// Only an UpdatePath sets parent keys (RFC 9420 §7.5). OpenMLS stages no
/// tree for a removed member; `process` checks the merged tree instead.
pub(super) fn staged_parents(
    crypto: &impl OpenMlsCrypto,
    group: &MlsGroup,
    staged: &StagedCommit,
) -> Result<(), MlsError> {
    if staged.self_removed() || staged.update_path_leaf_node().is_none() {
        return Ok(());
    }
    let tree = staged
        .export_ratchet_tree(crypto, group.export_ratchet_tree())
        .map_err(|_| MlsError::Library)?
        .ok_or(MlsError::Library)?;
    parents(tree.parents())
}

fn key(key: &EncryptionKey) -> Result<(), MlsError> {
    exact(leading_key_len(key)?)
}

fn exact(len: usize) -> Result<(), MlsError> {
    if len == XWING_PUBLIC_KEY {
        Ok(())
    } else {
        Err(MlsError::Leaf)
    }
}

/// The length of the key vector an encoding opens with; the top two bits of
/// an MLS varint give its size (RFC 9420 §2.1.2).
fn leading_key_len(value: &impl Serialize) -> Result<usize, MlsError> {
    let mut head = Head::default();
    value
        .tls_serialize(&mut head)
        .map_err(|_| MlsError::Library)?;
    let [a, b, c, d] = head.bytes.map(usize::from);
    match a >> 6 {
        0 => Ok(a & 0x3f),
        1 => Ok(((a & 0x3f) << 8) | b),
        2 => Ok(((a & 0x3f) << 24) | (b << 16) | (c << 8) | d),
        _ => Err(MlsError::Leaf),
    }
}

/// Keeps the first four bytes written and discards the rest.
#[derive(Default)]
struct Head {
    bytes: [u8; 4],
    filled: usize,
}

impl Write for Head {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let take = buf.len().min(4 - self.filled);
        let end = self.filled + take;
        if let (Some(dst), Some(src)) = (self.bytes.get_mut(self.filled..end), buf.get(..take)) {
            dst.copy_from_slice(src);
        }
        self.filled = end;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use ed25519_dalek::SigningKey;

    use super::super::tests::key as signer;
    use super::super::{Change, Mls};
    use super::*;
    use crate::tokens::key_package_ref;

    #[test]
    fn only_an_x_wing_length_passes() {
        for n in [0, 32, 63, 64, 1183, 1215, 1217] {
            assert!(matches!(
                key(&EncryptionKey::from(vec![7; n])),
                Err(MlsError::Leaf)
            ));
        }
        assert!(key(&EncryptionKey::from(vec![7; 1216])).is_ok());
        let short = ParentNode::from(EncryptionKey::from(vec![7; 1183]));
        assert!(matches!(parents([&short]), Err(MlsError::Leaf)));
        let full = ParentNode::from(EncryptionKey::from(vec![7; 1216]));
        assert!(parents([&full]).is_ok());
    }

    #[test]
    fn our_own_package_passes() {
        let mls = Mls::new(&signer(1), &signer(2), vec![]).unwrap();
        let (bytes, _) = mls.key_package(false).unwrap();
        assert!(package(&mls.package(&bytes).unwrap()).is_ok());
    }

    #[test]
    fn a_short_init_key_is_refused_at_claim_and_before_the_seal() {
        let ana = Mls::new(&signer(1), &signer(2), vec![]).unwrap();
        let ben = Mls::new(&signer(3), &signer(4), vec![]).unwrap();
        let mut group = ana.create_group(None, "creator@cell.test").unwrap();
        let (bytes, _) = ben.key_package(false).unwrap();
        let crafted = short_init_key(&bytes, &signer(4), 1183);
        let accepted = ana.package(&crafted).unwrap();
        assert!(matches!(
            ana.claimed_person_package(&crafted, &ben.identity),
            Err(MlsError::Leaf)
        ));
        let change = Change {
            adds: vec![(accepted, key_package_ref(&crafted, "cell.test"))],
            ..Change::default()
        };
        assert!(matches!(
            ana.commit(&mut group, &change),
            Err(MlsError::Leaf)
        ));
        assert!(group.pending_commit().is_none());
    }

    /// Ben's package with its init key cut to `len`, re-signed (RFC 9420 §5.1.2, §10).
    fn short_init_key(bytes: &[u8], device: &SigningKey, len: usize) -> Vec<u8> {
        use ed25519_dalek::Signer as _;
        // version and suite (4 bytes), then the 1216-byte key behind a 2-byte varint.
        let key_end = 4 + 2 + XWING_PUBLIC_KEY;
        // The Ed25519 signature closes it: varint 64 (0x40 0x40), then 64 bytes.
        let tbs_end = bytes.len() - 66;
        let mut tbs = bytes[..4].to_vec();
        vl(&mut tbs, &bytes[6..6 + len]);
        tbs.extend_from_slice(&bytes[key_end..tbs_end]);
        let mut content = Vec::new();
        vl(&mut content, b"MLS 1.0 KeyPackageTBS");
        vl(&mut content, &tbs);
        let signature = device.sign(&content).to_bytes();
        vl(&mut tbs, &signature);
        tbs
    }

    fn vl(out: &mut Vec<u8>, bytes: &[u8]) {
        match bytes.len() {
            n if n < 64 => out.push(u8::try_from(n).unwrap()),
            n => out.extend_from_slice(&(0x4000 | u16::try_from(n).unwrap()).to_be_bytes()),
        }
        out.extend_from_slice(bytes);
    }
}
