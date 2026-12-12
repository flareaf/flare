//! A private own-group's initial tree and staged changes contain only this
//! account's authenticated devices (ARCHITECTURE.md D5/D12, envelopes.md E4).

use openmls::prelude::{LeafNodeIndex, MlsGroup, StagedCommit, StagedWelcome};

use super::super::{Leaf, Mls, MlsError, check_leaf, ext, group::check_commit};
use super::check_role;
use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::credential::Kind;

pub(in crate::mls) fn require_own(identity: &[u8; 32], leaf: &Leaf) -> Result<(), MlsError> {
    if &leaf.identity != identity || leaf.kind != Kind::Device {
        return Err(MlsError::Policy);
    }
    Ok(())
}

pub(in crate::mls) fn check_own_welcome(
    welcome: &StagedWelcome,
    own: &[u8; 32],
    expected: Option<&[u8]>,
) -> Result<(), MlsError> {
    let group = welcome.group_context();
    if expected.is_some_and(|id| group.group_id().as_slice() != id) {
        return Err(MlsError::Policy);
    }
    let mut context = ext::read(group.extensions())?.ok_or(MlsError::Policy)?;
    if context.state.is_some() || context.has_agent_cards {
        return Err(MlsError::Policy);
    }
    for member in welcome.members() {
        let leaf = check_leaf(&member.credential, &member.signature_key)?;
        require_own(own, &leaf)?;
        if context.refs.0.remove(&b64url(&leaf.subject_key)).is_none() {
            return Err(MlsError::Policy);
        }
    }
    if !context.refs.0.is_empty() {
        return Err(MlsError::Policy);
    }
    Ok(())
}

pub(in crate::mls) fn check_own(
    mls: &Mls,
    group: &MlsGroup,
    committer: LeafNodeIndex,
    staged: &StagedCommit,
    now: u64,
) -> Result<(), MlsError> {
    check_commit(staged, now)?;
    check_role(group, committer, staged, None, Some(&mls.identity))
}

impl Mls {
    pub(crate) fn check_pending_own(&self, group: &MlsGroup) -> Result<(), MlsError> {
        let staged = group.pending_commit().ok_or(MlsError::Library)?;
        self.check_own_leaf()?;
        check_own(self, group, group.own_leaf_index(), staged, unix_seconds())
    }
}
