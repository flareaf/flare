//! Voluntary removal proposals use MLS ciphertext and are committed by a
//! different member (docs/guidelines/envelopes.md E1, E4; delivery.md D15).

use openmls::prelude::tls_codec::Serialize as _;
use openmls::prelude::{LeafNodeIndex, MlsGroup, StagedCommit};

use super::{Mls, MlsError, member_key, members, policy};

pub(crate) fn leaves_of(group: &MlsGroup, key: &[u8; 32]) -> Vec<LeafNodeIndex> {
    members(group)
        .filter_map(|leaf| {
            let (index, leaf) = leaf.ok()?;
            (member_key(&leaf) == *key).then_some(index)
        })
        .collect()
}

pub(crate) fn lowest_other_leaf(group: &MlsGroup, leaver: &[u8; 32]) -> Option<u32> {
    members(group)
        .filter_map(|leaf| {
            let (index, leaf) = leaf.ok()?;
            (member_key(&leaf) != *leaver).then_some(index.u32())
        })
        .min()
}

/// Member keys in removal proposals made by those same members. Compute
/// before merging, when the proposal's sender and target still exist.
pub(crate) fn voluntary(
    group: &MlsGroup,
    staged: &StagedCommit,
) -> Result<Vec<[u8; 32]>, MlsError> {
    let mut left = Vec::new();
    for proposal in staged.remove_proposals() {
        let removed = proposal.remove_proposal().removed();
        if policy::is_self_remove(group, proposal.sender(), removed)? {
            let leaf = group.member_at(removed).ok_or(MlsError::Leaf)?;
            let key = member_key(&super::admitted_leaf(
                &leaf.credential,
                &leaf.signature_key,
            )?);
            if !left.contains(&key) {
                left.push(key);
            }
        }
    }
    Ok(left)
}

impl Mls {
    pub(crate) fn propose_leave(&self, group: &mut MlsGroup) -> Result<Vec<Vec<u8>>, MlsError> {
        self.check_own_leaf()?;
        leaves_of(group, &self.identity)
            .into_iter()
            .map(|index| {
                let (proposal, _) = group
                    .propose_remove_member(self.provider(), &self.signer, index)
                    .map_err(|_| MlsError::Library)?;
                proposal
                    .tls_serialize_detached()
                    .map_err(|_| MlsError::Library)
            })
            .collect()
    }
}
