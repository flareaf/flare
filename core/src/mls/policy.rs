//! Validate a staged MLS commit against its prior epoch before merging
//! (wireframes 11.2, 11.6; ARCHITECTURE.md §4, §7;
//! docs/guidelines/envelopes.md E4; decisions Q8 and Q28).

mod own;

pub(super) use own::{check_own, check_own_welcome, require_own};

use std::collections::{BTreeMap, BTreeSet};

use openmls::prelude::tls_codec::Serialize as _;
use openmls::prelude::*;

use super::ext::{self, GroupState, LeafRefs, Who};
use super::{
    Leaf, MlsError, admitted_leaf, check_leaf_at, legacy, member_key, members as admitted_members,
    scoped_agents,
};
use crate::codec::{b64url, sha256};
use crate::credential::Kind;

/// Match the exact old leaf; only staged-commit validation may defer expiry.
pub(super) fn sender_leaf(
    group: &MlsGroup,
    sender: &Sender,
    credential: &Credential,
    now: Option<u64>,
) -> Result<(LeafNodeIndex, Leaf), MlsError> {
    let Sender::Member(index) = sender else {
        return Err(MlsError::Leaf);
    };
    let member = group
        .member_at(*index)
        .filter(|member| &member.credential == credential)
        .ok_or(MlsError::Leaf)?;
    let key = &member.signature_key;
    let leaf = match now {
        Some(now) => check_leaf_at(credential, key, now)?,
        None => super::leaf(super::read_envelope(credential, true)?, key)?,
    };
    Ok((*index, leaf))
}

pub(super) fn is_self_remove(
    group: &MlsGroup,
    sender: &Sender,
    removed: LeafNodeIndex,
) -> Result<bool, MlsError> {
    let Sender::Member(index) = sender else {
        return Ok(false);
    };
    let origin = group.member_at(*index).ok_or(MlsError::Policy)?;
    let target = group.member_at(removed).ok_or(MlsError::Policy)?;
    let origin = admitted_leaf(&origin.credential, &origin.signature_key)?;
    let target = admitted_leaf(&target.credential, &target.signature_key)?;
    Ok(same_member(&origin, &target))
}

/// Pending by-reference leaves an account (or agent) has authorized itself.
pub fn self_removals(group: &MlsGroup, member: &[u8; 32]) -> Result<Vec<LeafNodeIndex>, MlsError> {
    let mut indexes = BTreeSet::new();
    for queued in group.pending_proposals() {
        let Proposal::Remove(remove) = queued.proposal() else {
            continue;
        };
        let index = remove.removed();
        if queued.proposal_or_ref_type() != ProposalOrRefType::Reference
            || !is_self_remove(group, queued.sender(), index)?
        {
            continue;
        }
        let target = group.member_at(index).ok_or(MlsError::Policy)?;
        let target = admitted_leaf(&target.credential, &target.signature_key)?;
        if &member_key(&target) == member {
            indexes.insert(index.u32());
        }
    }
    Ok(indexes.into_iter().map(LeafNodeIndex::new).collect())
}
fn same_member(left: &Leaf, right: &Leaf) -> bool {
    left.kind == right.kind && member_key(left) == member_key(right)
}

fn is_admin(state: &GroupState, leaf: &Leaf) -> bool {
    leaf.kind == Kind::Device && state.is_admin(&member_key(leaf))
}

/// Check only after E4 authenticates the sender, added leaves and updates.
/// A removed recipient has no staged ratchet tree API, so derive the same
/// footprint on every device from the staged proposal queue and update path.
pub(super) fn check(
    group: &MlsGroup,
    committer: LeafNodeIndex,
    staged: &StagedCommit,
    legacy_refs: Option<&LeafRefs>,
) -> Result<(), MlsError> {
    check_role(group, committer, staged, legacy_refs, None)
}

fn check_role(
    group: &MlsGroup,
    committer: LeafNodeIndex,
    staged: &StagedCommit,
    legacy_refs: Option<&LeafRefs>,
    own: Option<&[u8; 32]>,
) -> Result<(), MlsError> {
    let before = ext::read(group.extensions())?;
    let after = ext::read(staged.group_context().extensions())?;
    if own.is_some()
        && (before
            .as_ref()
            .is_none_or(|context| context.state.is_some() || context.has_agent_cards)
            || after
                .as_ref()
                .is_some_and(|context| context.has_agent_cards))
    {
        return Err(MlsError::Policy);
    }
    let (before, after) = match (before, after) {
        (None, None) if staged.add_proposals().next().is_none() => {
            return check_legacy_updates(group, committer, staged);
        }
        (None, Some(after)) => {
            return legacy::check_upgrade(group, staged, &after, legacy_refs)
                .and_then(|()| check_legacy_updates(group, committer, staged));
        }
        (Some(before), Some(after)) if before.state.is_some() == after.state.is_some() => {
            (before, after)
        }
        _ => return Err(MlsError::Policy),
    };
    let members = admitted_members(group)
        .map(|member| {
            let (index, leaf) = member?;
            if let Some(own) = own {
                require_own(own, &leaf)?;
            }
            Ok((index.u32(), leaf))
        })
        .collect::<Result<BTreeMap<_, _>, MlsError>>()?;
    let committer_leaf = members.get(&committer.u32()).ok_or(MlsError::Policy)?;
    let by_agent = committer_leaf.kind == Kind::Agent;
    if by_agent && staged.add_proposals().next().is_some() {
        return Err(MlsError::Policy);
    }
    let admin = before
        .state
        .as_ref()
        .is_some_and(|s| is_admin(s, committer_leaf));
    let may_add = !by_agent
        && before
            .state
            .as_ref()
            .is_none_or(|s| s.add_members == Who::Everyone || admin);

    ext::check_refs(before.state.as_ref(), &before.refs, members.values())?;
    // Closing an engagement removes its agent; ext::check_lifecycle says who may.
    let closing = ext::closes(before.state.as_ref(), after.state.as_ref());
    // This client uses ordinary Remove proposals on the private MLS wire.
    let mut context_proposed = false;
    for queued in staged.queued_proposals() {
        match queued.proposal() {
            Proposal::GroupContextExtensions(_) => context_proposed = true,
            Proposal::SelfRemove => return Err(MlsError::Policy),
            _ => (),
        }
    }
    if !context_proposed
        && (staged.add_proposals().next().is_some() || staged.remove_proposals().next().is_some())
    {
        return Err(MlsError::Policy);
    }

    let mut removed = BTreeSet::new();
    let mut removed_refs = BTreeSet::new();
    let mut refs = before.refs;
    for remove in staged.queued_proposals() {
        let Proposal::Remove(proposal) = remove.proposal() else {
            continue;
        };
        let index = proposal.removed();
        let target = members.get(&index.u32()).ok_or(MlsError::Policy)?;
        if !removed.insert(index.u32()) {
            return Err(MlsError::Policy);
        }
        let self_remove = match remove.sender() {
            Sender::Member(sender) => members
                .get(&sender.u32())
                .is_some_and(|origin| same_member(origin, target)),
            _ => false,
        };
        let may_remove = if target.kind == Kind::Agent {
            (self_remove && remove.proposal_or_ref_type() == ProposalOrRefType::Reference)
                || (remove.sender() == &Sender::Member(committer)
                    && (closing
                        || scoped_agents::may_remove_agent(
                            before.state.as_ref(),
                            committer_leaf,
                            target,
                        )))
        } else {
            self_remove
                || (may_add
                    && (admin || !before.state.as_ref().is_some_and(|s| is_admin(s, target))))
        };
        if !may_remove {
            return Err(MlsError::Policy);
        }
        let reference = refs
            .0
            .remove(&b64url(&target.subject_key))
            .ok_or(MlsError::Policy)?;
        removed_refs.insert(reference);
    }
    for update in staged.update_proposals() {
        let Sender::Member(index) = update.sender() else {
            return Err(MlsError::Policy);
        };
        if removed.contains(&index.u32()) {
            return Err(MlsError::Policy);
        }
        let old = members.get(&index.u32()).ok_or(MlsError::Policy)?;
        check_unchanged(old, update.update_proposal().leaf_node())?;
    }
    if let Some(path) = staged.update_path_leaf_node() {
        check_unchanged(committer_leaf, path)?;
    }

    let mut people = BTreeSet::new();
    let mut agents = BTreeSet::new();
    let mut adds_agent = false;
    for (index, leaf) in &members {
        if !removed.contains(index) {
            record_member(leaf, &mut people, &mut agents);
        }
    }
    for add in staged.add_proposals() {
        let package = add.add_proposal().key_package();
        let leaf = package.leaf_node();
        let leaf = admitted_leaf(leaf.credential(), leaf.signature_key().as_slice())?;
        if let Some(own) = own {
            require_own(own, &leaf)?;
        }
        if leaf.kind == Kind::Agent {
            adds_agent = true;
        } else if !may_add && !members.values().any(|other| same_member(other, &leaf)) {
            return Err(MlsError::Policy);
        }
        check_add_ref(&mut refs, &after.refs, &removed_refs, &leaf, package)?;
        record_member(&leaf, &mut people, &mut agents);
    }
    if refs != after.refs {
        return Err(MlsError::Policy);
    }
    scoped_agents::check_agent_count(after.state.as_ref(), agents.len())?;
    if after.state.is_none() && (before.has_agent_cards || after.has_agent_cards) {
        scoped_agents::check_direct(members.values(), &people, adds_agent)?;
    }
    if let (Some(old), Some(new)) = (&before.state, &after.state) {
        if old.agent_chat != new.agent_chat {
            return Err(MlsError::Policy);
        }
        ext::check_agent_room(
            Some(new),
            &people,
            &agents,
            staged.group_context().extensions(),
        )?;
        if by_agent && old != new {
            // A departure can prune its own grant; an agent cannot change
            // settings or grant posting to itself or other members.
            let mut unchanged = old.clone();
            unchanged.posting_agents.retain(|key| agents.contains(key));
            if unchanged != *new {
                return Err(MlsError::Policy);
            }
        }
        let may_set_posters =
            admin || (old.admins.is_empty() && committer_leaf.kind == Kind::Device);
        check_settings(old, new, admin, may_set_posters, &people, &agents)?;
    }
    Ok(())
}

fn check_legacy_updates(
    group: &MlsGroup,
    committer: LeafNodeIndex,
    staged: &StagedCommit,
) -> Result<(), MlsError> {
    let check = |index, leaf: &LeafNode| {
        let old = group.member_at(index).ok_or(MlsError::Policy)?;
        check_unchanged(&admitted_leaf(&old.credential, &old.signature_key)?, leaf)
    };
    for update in staged.update_proposals() {
        let Sender::Member(index) = update.sender() else {
            return Err(MlsError::Policy);
        };
        check(*index, update.update_proposal().leaf_node())?;
    }
    if let Some(path) = staged.update_path_leaf_node() {
        check(committer, path)?;
    }
    Ok(())
}

fn record_member(leaf: &Leaf, people: &mut BTreeSet<String>, agents: &mut BTreeSet<String>) {
    let members = match leaf.kind {
        Kind::Device => people,
        Kind::Agent => agents,
    };
    members.insert(b64url(&member_key(leaf)));
}

/// Updates can replace the encryption key, but not move a signature to a
/// different account or make its stored server reference name a different key.
fn check_unchanged(old: &Leaf, new: &LeafNode) -> Result<(), MlsError> {
    let new = admitted_leaf(new.credential(), new.signature_key().as_slice())?;
    if new.subject_key != old.subject_key || new.identity != old.identity || new.kind != old.kind {
        return Err(MlsError::Policy);
    }
    Ok(())
}

fn check_add_ref(
    refs: &mut LeafRefs,
    after: &LeafRefs,
    removed_refs: &BTreeSet<String>,
    leaf: &Leaf,
    package: &KeyPackage,
) -> Result<(), MlsError> {
    let key = b64url(&leaf.subject_key);
    let value = after.0.get(&key).ok_or(MlsError::Policy)?;
    let (digest, _) = value.split_once('@').ok_or(MlsError::Policy)?;
    let canonical = package
        .tls_serialize_detached()
        .map_err(|_| MlsError::Policy)?;
    if digest != b64url(&sha256(&canonical))
        || removed_refs.contains(value)
        || refs.0.insert(key, value.clone()).is_some()
    {
        return Err(MlsError::Policy);
    }
    Ok(())
}

fn check_settings(
    old: &GroupState,
    new: &GroupState,
    admin: bool,
    may_set_posters: bool,
    people: &BTreeSet<String>,
    agents: &BTreeSet<String>,
) -> Result<(), MlsError> {
    if new.admins.iter().any(|key| !people.contains(key)) {
        return Err(MlsError::Policy);
    }
    if new.posting_agents.iter().any(|key| !agents.contains(key))
        || (!may_set_posters
            && !old
                .posting_agents
                .iter()
                .filter(|key| agents.contains(*key))
                .eq(&new.posting_agents))
    {
        return Err(MlsError::Policy);
    }
    if admin || old.admins.is_empty() {
        return Ok(());
    }
    // Scrubbing departed admins is bookkeeping, not a change of authority.
    if old.add_members != new.add_members
        || old.change_settings != new.change_settings
        || old.send_messages != new.send_messages
        || !old
            .admins
            .iter()
            .filter(|key| people.contains(*key))
            .eq(&new.admins)
    {
        return Err(MlsError::Policy);
    }
    if old.change_settings == Who::Admins
        && (old.name != new.name
            || old.photo != new.photo
            || old.agents != new.agents
            || old.sensitive != new.sensitive
            || old.link_asks_admins != new.link_asks_admins
            || old.agents_answer_people_only != new.agents_answer_people_only)
    {
        return Err(MlsError::Policy);
    }
    Ok(())
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
