//! Rebuild an agent question only while the origin, key and room still
//! match its authenticated binding (envelopes.md E4; delivery.md D16–D17).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::{offers, policy, vote_intent};
use crate::agent_card;
use crate::clock::unix_seconds;
use crate::codec::unb64url;
use crate::mls::{self, AgentProposal, group_state};
use crate::session::{Failure, Session};
use crate::store::{StoreError, agent_votes, chats::Chat, outbox::ProposalWork};
use crate::tokens::key_package_ref;

pub(crate) fn received(
    conn: &Connection,
    chat_id: &str,
    epoch: u64,
    proposal: &AgentProposal,
) -> Result<(), StoreError> {
    let binding = agent_votes::Binding {
        agent_key: proposal.agent_key,
        sponsor: proposal.sponsor,
        proposer: proposal.proposer,
        package_digest: proposal.package_digest,
        expires_at: proposal.expires_at,
        epoch,
    };
    agent_votes::propose(conn, chat_id, &binding, None)?;
    Ok(())
}

pub(crate) fn prepare(
    session: &Session,
    chat: &Chat,
    group: &mut MlsGroup,
    plaintext: &[u8],
) -> Result<Option<Vec<u8>>, Failure> {
    let expected: ProposalWork = serde_json::from_slice(plaintext).map_err(|_| Failure::Store)?;
    let Some(held) = agent_votes::get(session.store.conn(), &chat.id, &expected.agent_key)? else {
        return Ok(None);
    };
    if expected.epoch != group.epoch().as_u64()
        || expected.epoch != held.binding.epoch
        || held.state != agent_votes::State::Open
        || held.binding.proposer != session.net.subject_key()
        || held.binding.sponsor != session.identity
        || held.key_package.as_ref() != Some(&expected.package)
        || held.binding.expires_at <= unix_seconds()
    {
        return Ok(None);
    }
    let card = held.card.as_deref().ok_or(Failure::Policy)?;
    let bytes = unb64url(&expected.package.bytes).ok_or(Failure::Policy)?;
    let host = &session.net.client.cell().host;
    if key_package_ref(&bytes, host) != expected.package.server_ref {
        return Err(Failure::Policy);
    }
    let key =
        session
            .mls
            .claimed_agent_package(&bytes, &session.identity, &expected.agent_key, card)?;
    Ok(Some(session.mls.propose_agent(group, &key)?))
}

/// On an authenticated merge, close proposals for admitted agents and
/// keep this device's still-open questions available in the new epoch.
pub(crate) fn merged(
    conn: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    device: &[u8; 32],
) -> Result<bool, StoreError> {
    if chat.internal || !group.is_active() {
        return Ok(false);
    }
    let held = agent_votes::list(conn, &chat.id)?;
    if held.is_empty() {
        return Ok(false);
    }
    let state = group_state(group);
    let people = vote_intent::people(group, state.as_ref()).map_err(|_| StoreError::Db)?;
    let epoch = group.epoch().as_u64();
    let now = unix_seconds();
    let mut queued = false;
    for proposal in held {
        let mut binding = proposal.binding;
        let live = group
            .members()
            .any(|member| member.signature_key.as_slice() == binding.agent_key);
        if live
            && matches!(
                proposal.state,
                agent_votes::State::Open | agent_votes::State::Adding
            )
        {
            agent_votes::transition(
                conn,
                &chat.id,
                &binding,
                proposal.state,
                agent_votes::State::Added,
            )?;
            continue;
        }
        if matches!(
            proposal.state,
            agent_votes::State::Open | agent_votes::State::Adding
        ) && state
            .as_ref()
            .is_some_and(|state| state.agents == mls::AgentPolicy::Forbid)
        {
            agent_votes::transition(
                conn,
                &chat.id,
                &binding,
                proposal.state,
                agent_votes::State::Refused,
            )?;
            continue;
        }
        let (Some(package), Some(card)) = (proposal.key_package.as_ref(), proposal.card.as_deref())
        else {
            continue;
        };
        if proposal.state != agent_votes::State::Open
            || binding.proposer != *device
            || binding.expires_at <= now
            || binding.epoch >= epoch
        {
            continue;
        }
        let proof = agent_card::verify(card).map_err(|_| StoreError::Db)?;
        if policy::may_add(state.as_ref(), chat, &proof, &binding.sponsor).is_err() {
            agent_votes::transition(
                conn,
                &chat.id,
                &binding,
                agent_votes::State::Open,
                agent_votes::State::Refused,
            )?;
            continue;
        }
        if vote_intent::settle(conn, chat, &proposal, &people, device)? {
            queued = true;
        } else if agent_votes::replay(conn, &chat.id, &binding, epoch)? {
            binding.epoch = epoch;
            offers::queue(conn, &chat.id, &binding, package, card)?;
            queued = true;
        }
    }
    Ok(queued)
}
