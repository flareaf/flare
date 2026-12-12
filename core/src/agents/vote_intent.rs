//! A vote accepts only the authenticated people's approvals. Only the
//! device holding the exact claimed package may queue the admission
//! (ARCHITECTURE.md §6; wireframes 4.6–4.8, Q10 and Q21).

use std::collections::BTreeSet;

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::policy::{self, Settled};
use crate::clock::unix_seconds;
use crate::credential::Kind;
use crate::mls::{self, GroupState};
use crate::session::Failure;
use crate::store::{
    StoreError, agent_votes, agents,
    chats::Chat,
    members::{Member, MemberKind},
    outbox,
};
use crate::sync::commit::CommitIntent;

/// Devices are not votes. Resolve distinct authenticated human identities
/// and the current group's admin policy, even in a direct without a roster.
pub(super) fn people(group: &MlsGroup, state: Option<&GroupState>) -> Result<Vec<Member>, Failure> {
    let mut identities = BTreeSet::new();
    for leaf in mls::members(group) {
        let (_, leaf) = leaf?;
        if leaf.kind == Kind::Device {
            identities.insert(leaf.identity);
        }
    }
    Ok(identities
        .into_iter()
        .map(|identity| Member {
            identity,
            name: None,
            kind: MemberKind::Person,
            admin: state.is_some_and(|state| state.is_admin(&identity)),
        })
        .collect())
}

/// Returns whether the proposing device queued a commit. A sibling can
/// learn or vote on this proposal, but never spends the origin's package.
pub(super) fn settle(
    conn: &Connection,
    chat: &Chat,
    proposal: &agent_votes::Proposal,
    people: &[Member],
    device: &[u8; 32],
) -> Result<bool, StoreError> {
    let binding = &proposal.binding;
    if proposal.state != agent_votes::State::Open
        || binding.proposer != *device
        || binding.expires_at <= unix_seconds()
    {
        return Ok(false);
    }
    let (Some(package), Some(card)) = (proposal.key_package.as_ref(), proposal.card.as_ref())
    else {
        return Ok(false);
    };
    let voters = policy::voters(chat, people, &binding.sponsor);
    let answers = agent_votes::answers(conn, &chat.id, &binding.agent_key)?;
    let (_, decision) = policy::tally(&voters, &answers);
    match decision {
        Settled::Open => Ok(false),
        Settled::Refused => {
            agent_votes::transition(
                conn,
                &chat.id,
                binding,
                agent_votes::State::Open,
                agent_votes::State::Refused,
            )?;
            Ok(false)
        }
        Settled::Add => {
            let Some(actor) = agents::by_key(conn, &binding.agent_key)?
                .filter(|actor| actor.state != agents::State::Revoked)
            else {
                return Ok(false);
            };
            if !agent_votes::transition(
                conn,
                &chat.id,
                binding,
                agent_votes::State::Open,
                agent_votes::State::Adding,
            )? {
                return Ok(false);
            }
            outbox::queue_intent(
                conn,
                &chat.id,
                &CommitIntent::AddAgent {
                    agent_id: actor.id,
                    package: package.clone(),
                    card: card.clone(),
                },
                unix_seconds(),
            )?;
            Ok(true)
        }
    }
}
