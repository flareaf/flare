//! Whether an agent may be added and what settles an Ask first vote
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E4;
//! docs/guidelines/agents.md A8; Q7, Q9, Q10, Q21, Q31).

use std::collections::HashMap;

use super::conversation_outcome::{AddAgent, Tally};
use super::scope::{Admit, admits};
use crate::agent_card::AgentCard;
use crate::mls::{AgentPolicy, GroupState, OPEN_GROUP_MAX};
use crate::outcome::ChatKind;
use crate::store::chats::Chat;
use crate::store::members::{Member, MemberKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddPath {
    CommitNow,
    Propose,
}

/// The caller supplies authenticated MLS state. A missing state is supported
/// only in a modern refs-only person direct, never in a legacy or own group.
pub(crate) fn may_add(
    state: Option<&GroupState>,
    chat: &Chat,
    card: &AgentCard,
    me: &[u8; 32],
) -> Result<AddPath, AddAgent> {
    if card.sponsor_key().ok().as_ref() != Some(me) {
        return Err(AddAgent::NotSponsor);
    }
    let room = state.and_then(|state| state.agent_chat.as_deref());
    if chat.internal {
        return Err(AddAgent::Forbidden);
    }
    if room.is_some() || chat.kind == ChatKind::Agent {
        if chat.kind != ChatKind::Agent
            || room != Some(card.agent_key.as_str())
            || !card
                .agent_key()
                .is_ok_and(|key| chat.peer_identity.as_deref() == Some(key.as_slice()))
        {
            return Err(AddAgent::NotInCard);
        }
    } else if admits(card, state, &chat.mls_group_id) == Admit::No {
        return Err(AddAgent::NotInCard);
    }
    match (chat.kind, state.map(|state| state.agents)) {
        (_, Some(AgentPolicy::Forbid)) => Err(AddAgent::Forbidden),
        (ChatKind::Person, _) | (_, Some(AgentPolicy::AskFirst)) => Ok(AddPath::Propose),
        (_, Some(AgentPolicy::Allow)) => Ok(AddPath::CommitNow),
        (_, None) => Err(AddAgent::Forbidden),
    }
}

/// `members` is the authenticated current roster, one row per member key.
/// Agent leaves are neither voters nor part of the human electorate size.
/// In a person direct the other account is the voter even on a device where
/// the local chat's `peer_identity` names the sponsor, not the voter.
pub(crate) fn voters(chat: &Chat, members: &[Member], sponsor: &[u8; 32]) -> Vec<[u8; 32]> {
    let humans = members
        .iter()
        .filter(|member| member.kind == MemberKind::Person);
    let admins_only = chat.kind == ChatKind::Group && humans.clone().count() > OPEN_GROUP_MAX;
    let direct_peer = chat
        .peer_identity
        .as_deref()
        .filter(|peer| chat.kind == ChatKind::Person && *peer != sponsor.as_slice());
    humans
        .filter(|member| {
            member.identity != *sponsor
                && (!admins_only || member.admin)
                && direct_peer.is_none_or(|peer| member.identity.as_slice() == peer)
        })
        .map(|member| member.identity)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    Add,
    Refused,
    Open,
}

pub(crate) fn tally(voters: &[[u8; 32]], answers: &HashMap<[u8; 32], bool>) -> (Tally, Settled) {
    let (mut allow, mut refuse) = (0_u32, 0_u32);
    for voter in voters {
        match answers.get(voter) {
            Some(true) => allow += 1,
            Some(false) => refuse += 1,
            None => {}
        }
    }
    let voters = voters.len() as u32;
    let settled = if voters == 0 || allow > voters / 2 {
        Settled::Add
    } else if refuse >= voters.div_ceil(2) {
        Settled::Refused
    } else {
        Settled::Open
    };
    (
        Tally {
            allow,
            refuse,
            voters,
        },
        settled,
    )
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
