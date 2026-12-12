//! Bind every admitted agent to its sponsor's private card before an MLS
//! epoch is accepted (ARCHITECTURE.md §6, §7; envelopes.md E4; agents.md A3).

use std::collections::BTreeSet;

use openmls::prelude::{
    Extension, LeafNode, LeafNodeIndex, MlsGroup, Proposal, ProposalOrRefType, Sender, StagedCommit,
};

use super::agent_cards::{self, Cards};
use super::{Leaf, MlsError, admitted_leaf, ext, scoped_agents};
use crate::agent_card::AgentCard;
use crate::credential::Kind;

/// The draft leaf extension was never used on the wire. It must not turn
/// a public KeyPackage or a newly signed leaf into a carrier for private cards,
/// and its encryption key must be one X-Wing key (envelopes.md E4).
pub(super) fn public_leaf(node: &LeafNode) -> Result<(), MlsError> {
    super::hpke_keys::leaf(node)?;
    if [0xF1A2, agent_cards::CONTEXT]
        .into_iter()
        .any(|tag| node.extensions().unknown(tag).is_some())
    {
        return Err(MlsError::Leaf);
    }
    Ok(())
}

/// A card must accompany its exact agent, but not a device. Without a `now`
/// this checks binding alone; a removed or quiet old leaf cannot block a
/// valid commit by consuming the remaining wall time of its card.
pub(super) fn member(cards: &Cards, leaf: &Leaf, now: Option<u64>) -> Result<(), MlsError> {
    match (leaf.kind, cards.get(&leaf.subject_key)) {
        (Kind::Device, None) => Ok(()),
        (Kind::Agent, Some(record)) => agent_cards::check_bound(leaf, &record.card, now),
        _ => Err(MlsError::Leaf),
    }
}

/// MLS already authenticated the sender's exact credential at a retained
/// past epoch. For the current epoch, a card can expire before the envelope.
pub(super) fn sender(group: &MlsGroup, leaf: &Leaf, now: u64) -> Result<(), MlsError> {
    if leaf.kind == Kind::Device {
        return Ok(());
    }
    let card =
        agent_cards::card_for(group.extensions(), &leaf.subject_key)?.ok_or(MlsError::Leaf)?;
    agent_cards::check_bound(leaf, &card, Some(now))
}

fn checked_node(node: &LeafNode) -> Result<Leaf, MlsError> {
    // The caller has already checked the staged signature and envelope.
    admitted_leaf(node.credential(), node.signature_key().as_slice())
}

fn old_member(group: &MlsGroup, index: LeafNodeIndex) -> Result<Leaf, MlsError> {
    let member = group.member_at(index).ok_or(MlsError::Leaf)?;
    admitted_leaf(&member.credential, &member.signature_key)
}

pub(super) fn check_replacement(
    old_leaf: &Leaf,
    old: &AgentCard,
    new_leaf: &Leaf,
    new: &AgentCard,
    now: u64,
) -> Result<(), MlsError> {
    agent_cards::check_bound(old_leaf, old, None)?;
    agent_cards::check_bound(new_leaf, new, Some(now))?;
    if new_leaf.not_after != Some(new.expires_at)
        || new_leaf.not_after <= old_leaf.not_after
        || new.expires_at <= old.expires_at
        || new.agent_key != old.agent_key
        || new.sponsor != old.sponsor
        || new.label != old.label
        || new.host != old.host
        || new.ai != old.ai
        || new.roles != old.roles
        || new.chats != old.chats
    {
        return Err(MlsError::Leaf);
    }
    Ok(())
}

/// An authenticated agent can replace its credential even after expiry, but
/// the commit must do nothing else. Check the staged proposal queue and both
/// contexts, not a caller's description of the commit.
pub(super) fn renewal(
    group: &MlsGroup,
    index: LeafNodeIndex,
    old: &Leaf,
    staged: &StagedCommit,
    now: u64,
) -> Result<bool, MlsError> {
    let Some(path) = staged
        .update_path_leaf_node()
        .filter(|_| old.kind == Kind::Agent)
    else {
        return Ok(false);
    };
    let replacement = checked_node(path)?;
    if replacement == *old {
        return Ok(false);
    }
    let mut proposals = staged.queued_proposals();
    let proposal = proposals.next().ok_or(MlsError::Leaf)?;
    if proposals.next().is_some()
        || !matches!(proposal.proposal(), Proposal::GroupContextExtensions(_))
        || proposal.sender() != &Sender::Member(index)
        || proposal.proposal_or_ref_type() != ProposalOrRefType::Proposal
    {
        return Err(MlsError::Policy);
    }
    let old_node = group
        .treesync()
        .full_leaves()
        .find_map(|(at, node)| (at == index).then_some(node))
        .ok_or(MlsError::Leaf)?;
    if old_node.capabilities() != path.capabilities() || old_node.extensions() != path.extensions()
    {
        return Err(MlsError::Policy);
    }
    let before = group.extensions();
    let after = staged.group_context().extensions();
    let unrelated = |extension: &&Extension| !matches!(extension, Extension::Unknown(tag, _) if *tag == agent_cards::CONTEXT);
    if !before
        .iter()
        .filter(unrelated)
        .eq(after.iter().filter(unrelated))
    {
        return Err(MlsError::Policy);
    }
    let before = Cards::read(before)?;
    let after = Cards::read(after)?;
    let key = &old.subject_key;
    if !before
        .records()
        .filter(|(subject, _)| *subject != key)
        .eq(after.records().filter(|(subject, _)| *subject != key))
    {
        return Err(MlsError::Policy);
    }
    let old_card = &before.get(key).ok_or(MlsError::Leaf)?.card;
    let new_card = &after.get(key).ok_or(MlsError::Leaf)?.card;
    check_replacement(old, old_card, &replacement, new_card, now)?;
    Ok(true)
}

/// Derive the exact post-commit agent keys from the authenticated old tree
/// and staged proposals. A removed recipient has no staged tree export.
pub(super) fn transition(
    group: &MlsGroup,
    committer: LeafNodeIndex,
    staged: &StagedCommit,
    now: u64,
) -> Result<(), MlsError> {
    let before_wire = group.extensions().unknown(agent_cards::CONTEXT);
    let after = staged.group_context().extensions();
    let after_wire = after.unknown(agent_cards::CONTEXT);
    // Read the potentially large registry only when a card changed or a
    // newly signed agent leaf needs it. Plain device traffic stays cheap.
    let before_changed = before_wire != after_wire;
    let mut additions = Vec::new();
    let mut updates = Vec::new();
    for add in staged.add_proposals() {
        let leaf = checked_node(add.add_proposal().key_package().leaf_node())?;
        if leaf.kind == Kind::Agent {
            if add.sender() != &Sender::Member(committer) {
                return Err(MlsError::Policy);
            }
            additions.push(leaf);
        }
    }
    for update in staged.update_proposals() {
        let leaf = checked_node(update.update_proposal().leaf_node())?;
        if leaf.kind == Kind::Agent {
            let Sender::Member(index) = update.sender() else {
                return Err(MlsError::Leaf);
            };
            updates.push((*index, leaf));
        }
    }
    if let Some(path) = staged.update_path_leaf_node() {
        let leaf = checked_node(path)?;
        if leaf.kind == Kind::Agent {
            updates.push((committer, leaf));
        }
    }
    let mut removed = BTreeSet::new();
    if before_wire.is_some() {
        for remove in staged.remove_proposals() {
            let leaf = old_member(group, remove.remove_proposal().removed())?;
            if leaf.kind == Kind::Agent {
                removed.insert(leaf.subject_key);
            }
        }
    }
    if !before_changed && additions.is_empty() && updates.is_empty() && removed.is_empty() {
        return Ok(());
    }

    let cards = Cards::read(after)?;
    let before_state = ext::group_state(group);
    let after_state = ext::state_of(after);
    let id = group.group_id().as_slice();
    let actor = if additions.is_empty() {
        None
    } else {
        Some(old_member(group, committer)?)
    };
    let mut added = BTreeSet::new();
    for leaf in &additions {
        let record = cards.get(&leaf.subject_key).ok_or(MlsError::Leaf)?;
        agent_cards::check_bound(leaf, &record.card, Some(now))?;
        scoped_agents::check_addition(
            id,
            before_state.as_ref(),
            after_state.as_ref(),
            actor.as_ref().ok_or(MlsError::Policy)?,
            leaf,
            &record.card,
        )?;
        if !added.insert(leaf.subject_key) || removed.contains(&leaf.subject_key) {
            return Err(MlsError::Leaf);
        }
    }
    // Only the exact self-renewal path above may replace a credential or card.
    for (index, leaf) in &updates {
        let old = old_member(group, *index)?;
        if old != *leaf {
            return Err(MlsError::Leaf);
        }
        let record = cards.get(&leaf.subject_key).ok_or(MlsError::Leaf)?;
        agent_cards::check_bound(leaf, &record.card, Some(now))?;
        scoped_agents::check_scope(id, after_state.as_ref(), &record.card)?;
    }
    if !before_changed {
        return if removed.is_empty() && added.is_empty() {
            Ok(())
        } else {
            Err(MlsError::Leaf)
        };
    }

    let before = Cards::read(group.extensions())?;
    for (key, old) in before.records() {
        if removed.contains(key) {
            if cards.get(key).is_some() {
                return Err(MlsError::Leaf);
            }
            continue;
        }
        let new = cards.get(key).ok_or(MlsError::Leaf)?;
        if new != old {
            return Err(MlsError::Leaf);
        }
    }
    for (key, _) in cards.records() {
        if before.get(key).is_none() && !added.contains(key) {
            return Err(MlsError::Leaf);
        }
    }
    Ok(())
}
