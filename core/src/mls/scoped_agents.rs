//! Authorize scoped agent Adds, encrypted proposals and removals
//! (ARCHITECTURE.md §6; envelopes.md E1, E4; agents.md A3, A4, A8; delivery.md D20).

use std::collections::BTreeSet;

use openmls::prelude::tls_codec::Serialize as _;
use openmls::prelude::{ExtensionType, KeyPackage, LeafNode, MlsGroup, OutgoingWireFormatPolicy};
use openmls_traits::OpenMlsProvider;

use super::ext::{self, AgentPolicy, GroupState};
use super::{Leaf, Mls, MlsError, agent_admission, agent_cards, check_leaf_at, legacy, members};
use crate::agent_card::{self, AgentCard};
use crate::agents::scope::{Admit, admits};
use crate::clock::unix_seconds;
use crate::codec::{b64url, sha256};
use crate::credential::Kind;

// The cell accepts that many ordered removals in one commit. Switching to
// Forbid must be able to remove the whole roster without an intermediate epoch.
const MAX_AGENT_LEAVES: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentProposal {
    pub sponsor: [u8; 32],
    pub proposer: [u8; 32],
    pub agent_key: [u8; 32],
    pub package_digest: [u8; 32],
    pub expires_at: u64,
}

impl AgentProposal {
    /// After matching an encrypted disclosure to this proposal's room,
    /// epoch, exact sender and package digest, verify its signed card.
    pub(crate) fn verify_card(
        &self,
        group_id: &[u8],
        state: Option<&GroupState>,
        bytes: &[u8],
        now: u64,
    ) -> Result<AgentCard, MlsError> {
        let card = agent_card::verify(bytes).map_err(|_| MlsError::Leaf)?;
        let leaf = Leaf {
            identity: self.sponsor,
            subject_key: self.agent_key,
            kind: Kind::Agent,
            not_after: Some(self.expires_at),
        };
        agent_cards::check_bound(&leaf, &card, Some(now))?;
        check_scope(group_id, state, &card)?;
        Ok(card)
    }
}

fn forbidden(state: Option<&GroupState>) -> bool {
    state.is_some_and(|state| state.agents == AgentPolicy::Forbid)
}

pub(super) fn check_agent_count(state: Option<&GroupState>, count: usize) -> Result<(), MlsError> {
    if count > MAX_AGENT_LEAVES || (count != 0 && forbidden(state)) {
        return Err(MlsError::Policy);
    }
    Ok(())
}

/// Preserve the two human accounts when adding an agent, and never replace
/// a known peer. A stranded direct can readmit its locally bound peer.
pub(super) fn check_direct<'a>(
    before: impl Iterator<Item = &'a Leaf>,
    after: &BTreeSet<String>,
    adds_agent: bool,
) -> Result<(), MlsError> {
    let before: BTreeSet<_> = before
        .filter(|leaf| leaf.kind == Kind::Device)
        .map(|leaf| b64url(&leaf.identity))
        .collect();
    if after.len() > 2
        || (before.len() == 2 && !after.is_subset(&before))
        || (adds_agent && (before.len() != 2 || &before != after))
    {
        return Err(MlsError::Policy);
    }
    Ok(())
}

/// Only the authenticated sponsor or a human settings editor may remove an
/// agent. The protocol's authenticated self-Remove is checked separately.
pub(crate) fn may_remove_agent(state: Option<&GroupState>, actor: &Leaf, target: &Leaf) -> bool {
    actor.kind == Kind::Device
        && target.kind == Kind::Agent
        && (actor.identity == target.identity
            || state.is_none_or(|state| state.may_change_settings(&actor.identity)))
}

/// The marker is exclusively the exact sponsor–agent room. Callers also
/// validate its complete roster with `ext::check_agent_room`. Otherwise
/// the card names the room or the room's grant admits it (A8).
pub(super) fn check_scope(
    group_id: &[u8],
    state: Option<&GroupState>,
    card: &AgentCard,
) -> Result<(), MlsError> {
    let in_scope = admits(card, state, group_id) != Admit::No;
    if forbidden(state) || !in_scope {
        return Err(MlsError::Policy);
    }
    Ok(())
}

fn check_sponsor(actor: &Leaf, agent: &Leaf) -> Result<(), MlsError> {
    if actor.kind != Kind::Device || agent.kind != Kind::Agent || actor.identity != agent.identity {
        return Err(MlsError::Policy);
    }
    Ok(())
}

/// Called after the new card and credential have been checked against each
/// other, and only for modern commits. Policy is separate from tally: a
/// receiver may not have seen the same votes and must not fork the group.
pub(super) fn check_addition(
    group_id: &[u8],
    before: Option<&GroupState>,
    after: Option<&GroupState>,
    actor: &Leaf,
    leaf: &Leaf,
    card: &AgentCard,
) -> Result<(), MlsError> {
    check_sponsor(actor, leaf)?;
    if forbidden(before) {
        return Err(MlsError::Policy);
    }
    check_scope(group_id, after, card)
}

pub(crate) fn supports_agents(leaf: &LeafNode) -> bool {
    leaf.capabilities()
        .extensions()
        .contains(&ExtensionType::Unknown(agent_cards::CONTEXT))
}

pub(super) fn public_package(package: &KeyPackage) -> Result<(), MlsError> {
    super::hpke_keys::init_key(package)?;
    // Check both extension lists; neither the package nor its public leaf
    // can carry the private card extension (or its historical draft tag).
    agent_admission::public_leaf(package.leaf_node())?;
    if [0xF1A2, agent_cards::CONTEXT]
        .into_iter()
        .any(|tag| package.extensions().unknown(tag).is_some())
    {
        return Err(MlsError::Leaf);
    }
    Ok(())
}

fn proposal_leaf(
    group: &MlsGroup,
    actor: &Leaf,
    package: &KeyPackage,
    now: u64,
) -> Result<Option<Leaf>, MlsError> {
    public_package(package)?;
    let node = package.leaf_node();
    let leaf = check_leaf_at(node.credential(), node.signature_key().as_slice(), now)?;
    if leaf.kind != Kind::Agent {
        return Ok(None);
    }
    check_sponsor(actor, &leaf)?;
    let context = ext::read(group.extensions())?.ok_or(MlsError::Policy)?;
    let state = context.state.as_ref();
    if forbidden(state) {
        return Err(MlsError::Policy);
    }
    if !legacy::supports_context(node.capabilities())
        || !supports_agents(node)
        || group
            .treesync()
            .full_leaves()
            .any(|(_, held)| !supports_agents(held))
    {
        return Err(MlsError::Outdated);
    }
    let marker = state.and_then(|state| state.agent_chat.as_deref());
    let mut people = BTreeSet::new();
    let mut agents = BTreeSet::new();
    let mut agent_count = 0;
    for entry in members(group) {
        let (_, held) = entry?;
        if held.subject_key == leaf.subject_key {
            return Err(MlsError::Policy);
        }
        match held.kind {
            Kind::Device if state.is_none() || marker.is_some() => {
                people.insert(b64url(&held.identity));
            }
            Kind::Agent => {
                agent_count += 1;
                if marker.is_some() {
                    agents.insert(b64url(&held.subject_key));
                }
            }
            _ => (),
        }
    }
    check_agent_count(state, agent_count + 1)?;
    if let Some(marker) = marker {
        ext::check_agent_room(state, &people, &agents, group.extensions())?;
        if marker != b64url(&leaf.subject_key) || !people.contains(&b64url(&actor.identity)) {
            return Err(MlsError::Policy);
        }
    } else if state.is_none() && people.len() != 2 {
        // A modern 1:1 with two humans is eligible; a refs-only own group
        // or a stranded 1:1 with only one human account cannot admit agents.
        return Err(MlsError::Policy);
    }
    Ok(Some(leaf))
}

pub(super) fn proposal(
    group: &MlsGroup,
    actor: &Leaf,
    package: &KeyPackage,
    now: u64,
) -> Result<Option<AgentProposal>, MlsError> {
    let Some(leaf) = proposal_leaf(group, actor, package, now)? else {
        return Ok(None);
    };
    let encoded = package
        .tls_serialize_detached()
        .map_err(|_| MlsError::Message)?;
    Ok(Some(AgentProposal {
        sponsor: leaf.identity,
        proposer: actor.subject_key,
        agent_key: leaf.subject_key,
        package_digest: sha256(&encoded),
        expires_at: leaf.not_after.ok_or(MlsError::Leaf)?,
    }))
}

impl Mls {
    /// An encrypted Add is a question, not permission to merge it later.
    /// Remove exactly its own reference, preserving any unrelated Leaves.
    pub(crate) fn propose_agent(
        &self,
        group: &mut MlsGroup,
        package: &KeyPackage,
    ) -> Result<Vec<u8>, MlsError> {
        if group.configuration().wire_format_policy().outgoing()
            != OutgoingWireFormatPolicy::AlwaysCiphertext
        {
            return Err(MlsError::Policy);
        }
        let now = unix_seconds();
        let own = group.own_leaf_node().ok_or(MlsError::Leaf)?;
        let actor = check_leaf_at(own.credential(), own.signature_key().as_slice(), now)?;
        if actor.subject_key.as_slice() != self.credential.signature_key.as_slice()
            || proposal_leaf(group, &actor, package, now)?.is_none()
        {
            return Err(MlsError::Policy);
        }
        let provider = self.provider();
        let (wire, reference) = group
            .propose_add_member(provider, &self.signer, package)
            .map_err(|_| MlsError::Library)?;
        group
            .remove_pending_proposal(provider.storage(), &reference)
            .map_err(|_| MlsError::Library)?;
        wire.tls_serialize_detached().map_err(|_| MlsError::Library)
    }
}

#[cfg(test)]
mod tests;
