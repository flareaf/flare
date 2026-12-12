//! Exact signature-key evidence from accepted MLS commits (ARCHITECTURE.md
//! D5, §8; docs/guidelines/envelopes.md E4).

use openmls::prelude::{LeafNodeIndex, MlsGroup, StagedCommit};

use std::collections::BTreeSet;

use super::{MlsError, admitted_leaf};
use crate::credential::Kind;

/// The signer and membership changes of a commit, relative to its old epoch.
#[derive(Debug)]
pub struct CommitLeaves {
    pub(crate) committer: [u8; 32],
    pub(crate) added: Vec<[u8; 32]>,
    pub(crate) removed: Vec<[u8; 32]>,
    pub(crate) joined_devices: BTreeSet<[u8; 32]>,
    /// An external commit: someone took an engagement's seat (K13).
    pub(crate) external: bool,
}

impl CommitLeaves {
    pub(crate) fn pending(group: &MlsGroup, staged: &StagedCommit) -> Result<Self, MlsError> {
        let committer = Self::key_at(group, group.own_leaf_index())?;
        Self::from_staged(group, staged, committer)
    }

    pub(super) fn from_staged(
        group: &MlsGroup,
        staged: &StagedCommit,
        committer: [u8; 32],
    ) -> Result<Self, MlsError> {
        let mut added = Vec::new();
        let mut joined_devices = BTreeSet::new();
        let proposals = staged.add_proposals();
        if staged.add_proposals().next().is_some() {
            let mut identities = BTreeSet::new();
            let mut subjects = BTreeSet::new();
            for member in super::members(group) {
                let (_, leaf) = member?;
                if leaf.kind == Kind::Device {
                    identities.insert(leaf.identity);
                    subjects.insert(leaf.subject_key);
                }
            }
            for add in proposals {
                let node = add.add_proposal().key_package().leaf_node();
                let leaf = admitted_leaf(node.credential(), node.signature_key().as_slice())?;
                added.push(leaf.subject_key);
                if leaf.kind == Kind::Device
                    && identities.contains(&leaf.identity)
                    && !subjects.contains(&leaf.subject_key)
                {
                    joined_devices.insert(leaf.identity);
                }
            }
        }
        // An Add can reuse an index removed in this commit. Look up removals
        // in the authenticated old tree, even when the recipient was removed.
        let removed = staged
            .remove_proposals()
            .map(|remove| Self::key_at(group, remove.remove_proposal().removed()))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            committer,
            added,
            removed,
            joined_devices,
            external: false,
        })
    }

    fn key_at(group: &MlsGroup, index: LeafNodeIndex) -> Result<[u8; 32], MlsError> {
        group
            .member_at(index)
            .ok_or(MlsError::Leaf)?
            .signature_key
            .as_slice()
            .try_into()
            .map_err(|_| MlsError::Leaf)
    }
}
