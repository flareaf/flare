//! In-place delivery reference bootstrap for an admitted pre-F1 direct
//! (docs/guidelines/envelopes.md E1, E4; delivery.md D9).

use openmls::prelude::*;

use super::ext::{self, Context, LeafRefs};
use super::{Leaf, MlsError, admitted_leaf};
use crate::codec::b64url;
use crate::credential::Kind;

#[cfg(test)]
#[path = "legacy_tests.rs"]
mod tests;

pub(crate) fn is_legacy(group: &MlsGroup) -> Result<bool, MlsError> {
    Ok(ext::read(group.extensions())?.is_none())
}

pub(super) fn supports_context(capabilities: &Capabilities) -> bool {
    ext::REQUIRED
        .iter()
        .all(|kind| capabilities.extensions().contains(kind))
        && capabilities.credentials().contains(&CredentialType::Basic)
}

/// OpenMLS checks the old tree's capabilities before applying a context
/// proposal, so each device must advertise support in an earlier epoch.
pub(crate) fn legacy_ready(group: &MlsGroup) -> bool {
    group
        .treesync()
        .full_leaves()
        .all(|(_, leaf)| supports_context(leaf.capabilities()))
}

pub(crate) fn legacy_needs_update(group: &MlsGroup) -> bool {
    group
        .own_leaf_node()
        .is_some_and(|leaf| !supports_context(leaf.capabilities()))
        && is_legacy(group) == Ok(true)
        && direct_pair(group).is_ok()
}

pub(super) fn bootstrap_extensions(
    group: &MlsGroup,
    refs: &LeafRefs,
) -> Result<Extensions<GroupContext>, MlsError> {
    if !is_legacy(group)? || !legacy_ready(group) {
        return Err(MlsError::Policy);
    }
    check_refs(group, refs)?;
    ext::extensions(None, refs)
}

pub(super) fn check_upgrade(
    group: &MlsGroup,
    staged: &StagedCommit,
    after: &Context,
    authenticated: Option<&LeafRefs>,
) -> Result<(), MlsError> {
    let extensions = staged.group_context().extensions();
    let mut proposals = staged.queued_proposals();
    if after.state.is_some()
        || extensions.iter().count() != 2
        || !extensions.required_capabilities().is_some_and(|required| {
            required.extension_types().len() == ext::REQUIRED.len()
                && required.proposal_types().is_empty()
                && required.credential_types() == [CredentialType::Basic]
        })
        || !matches!(
            proposals.next().map(QueuedProposal::proposal),
            Some(Proposal::GroupContextExtensions(_))
        )
        || proposals.next().is_some()
        || authenticated != Some(&after.refs)
        || !legacy_ready(group)
        || staged
            .update_path_leaf_node()
            .is_some_and(|leaf| !supports_context(leaf.capabilities()))
    {
        return Err(MlsError::Policy);
    }
    check_refs(group, &after.refs)
}

fn direct_pair(group: &MlsGroup) -> Result<[Leaf; 2], MlsError> {
    let mut leaves = group.treesync().full_leaves().map(|(_, leaf)| leaf);
    let first = leaves.next().ok_or(MlsError::Policy)?;
    let second = leaves.next().ok_or(MlsError::Policy)?;
    if leaves.next().is_some() {
        return Err(MlsError::Policy);
    }
    // Every existing leaf's binding was verified on admission (E4).
    let first = admitted_leaf(first.credential(), first.signature_key().as_slice())?;
    let second = admitted_leaf(second.credential(), second.signature_key().as_slice())?;
    if first.kind != Kind::Device
        || second.kind != Kind::Device
        || first.identity == second.identity
        || first.subject_key == second.subject_key
    {
        return Err(MlsError::Policy);
    }
    Ok([first, second])
}

fn check_refs(group: &MlsGroup, refs: &LeafRefs) -> Result<(), MlsError> {
    let [first, second] = direct_pair(group)?;
    let first = refs.0.get(&b64url(&first.subject_key));
    let second = refs.0.get(&b64url(&second.subject_key));
    if refs.0.len() != 2
        || !matches!((first, second), (Some(a), Some(b)) if a != b && ext::valid_ref(a) && ext::valid_ref(b))
    {
        return Err(MlsError::Policy);
    }
    Ok(())
}
