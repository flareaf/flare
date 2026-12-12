//! Agent proposals carry public credentials. The private disclosure is
//! separately encrypted and only informative when it matches that exact
//! MLS proposal (ARCHITECTURE.md §6; envelopes.md E4; wireframes 4.6–4.8).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::chat::AgentPackage;
use crate::agent_card::{AgentCard, MAX_CARD};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, unb64url};
use crate::content::{AgentOffer, Body, Envelope};
use crate::mls::{AgentProposal, group_state};
use crate::store::{StoreError, agent_votes, agent_votes::Binding, outbox};

fn subject(text: &str) -> Option<[u8; 32]> {
    if text.len() != 43 {
        return None;
    }
    unb64url(text)?.try_into().ok()
}

pub(super) fn queue(
    conn: &Connection,
    chat_id: &str,
    binding: &Binding,
    package: &AgentPackage,
    card: &[u8],
) -> Result<(), StoreError> {
    let now = unix_seconds();
    outbox::queue_proposal(conn, chat_id, binding, package, now)?;
    let payload = Body::AgentOffer(AgentOffer {
        agent: b64url(&binding.agent_key),
        package_digest: b64url(&binding.package_digest),
        card: b64url(card),
        epoch: binding.epoch,
    });
    let envelope = Envelope::new(new_id(), unix_millis(), payload);
    outbox::queue_control(conn, chat_id, &envelope, now)
}

/// Application messages alone cannot open a vote. The card also cannot
/// replace material for an earlier epoch or a competing device or package.
pub(crate) fn attach(
    conn: &Connection,
    chat_id: &str,
    group: &MlsGroup,
    epoch: u64,
    proposer: &[u8; 32],
    sponsor: &[u8; 32],
    offer: &AgentOffer,
) -> Result<Option<AgentCard>, StoreError> {
    if epoch != offer.epoch
        || epoch != group.epoch().as_u64()
        || offer.card.len() > (MAX_CARD * 4).div_ceil(3)
    {
        return Ok(None);
    }
    let (Some(agent_key), Some(digest)) = (subject(&offer.agent), subject(&offer.package_digest))
    else {
        return Ok(None);
    };
    let Some(held) = agent_votes::get(conn, chat_id, &agent_key)? else {
        return Ok(None);
    };
    let binding = &held.binding;
    if binding.epoch != epoch
        || binding.proposer != *proposer
        || binding.sponsor != *sponsor
        || binding.package_digest != digest
    {
        return Ok(None);
    }
    let Some(bytes) = unb64url(&offer.card) else {
        return Ok(None);
    };
    let proof = AgentProposal {
        sponsor: *sponsor,
        proposer: *proposer,
        agent_key,
        package_digest: digest,
        expires_at: binding.expires_at,
    };
    let Ok(card) = proof.verify_card(
        group.group_id().as_slice(),
        group_state(group).as_ref(),
        &bytes,
        unix_seconds(),
    ) else {
        return Ok(None);
    };
    Ok(agent_votes::attach_card(conn, chat_id, binding, &bytes)?.then_some(card))
}
