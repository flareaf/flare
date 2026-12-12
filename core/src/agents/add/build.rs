//! Rebuild an agent admission at the actual MLS epoch, including after a
//! detached tree upload (ARCHITECTURE.md §6; envelopes.md E4; delivery.md D20).

use openmls::prelude::MlsGroup;
use openmls::prelude::tls_codec::Serialize as _;

use crate::agent_card;
use crate::agents::chat::AgentPackage;
use crate::agents::policy::{self, AddPath, Settled};
use crate::agents::vote_intent::people;
use crate::clock::unix_seconds;
use crate::codec::unb64url;
use crate::credential::Kind;
use crate::groups::build::{Built, MAX_REFS, fits};
use crate::mls::{self, Change, group_state};
use crate::session::{Failure, Session};
use crate::store::{
    agent_votes, agents,
    chats::{Chat, ChatState},
};
use crate::tokens::key_package_ref;

pub(crate) fn admission(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
    id: &str,
    held: &AgentPackage,
    card_bytes: &[u8],
) -> Built {
    let conn = session.store.conn();
    let now = unix_seconds();
    let card = agent_card::verify(card_bytes).map_err(|_| Failure::Policy)?;
    let actor = agents::by_id(conn, id)?.ok_or(Failure::Policy)?;
    if actor.state == agents::State::Revoked
        || card.agent_key() != Ok(actor.key)
        || card.expires_at <= now
        || actor.card.as_deref() != Some(card_bytes)
        || chat.state != ChatState::Active
        || chat.group_id.is_none()
        || !group.is_active()
        || mls::is_legacy(group)?
    {
        return Err(Failure::Policy);
    }
    let mut leaves = 0;
    let mut agents = 0;
    for member in mls::members(group) {
        let (_, leaf) = member?;
        leaves += 1;
        if leaf.kind == Kind::Agent {
            agents += 1;
            if leaf.subject_key == actor.key {
                return Ok(None);
            }
        }
    }
    if !fits(leaves, 1) || agents == MAX_REFS {
        return Err(Failure::Policy);
    }

    let state = group_state(group);
    let path = policy::may_add(state.as_ref(), chat, &card, &session.identity)
        .map_err(|_| Failure::Policy)?;
    if path == AddPath::Propose {
        let proposal = agent_votes::get(conn, &chat.id, &actor.key)?.ok_or(Failure::Policy)?;
        if proposal.state != agent_votes::State::Adding
            || proposal.binding.proposer != session.net.subject_key()
            || proposal.key_package.as_ref() != Some(held)
            || proposal.card.as_deref() != Some(card_bytes)
        {
            return Err(Failure::Policy);
        }
        let voters = policy::voters(chat, &people(group, state.as_ref())?, &session.identity);
        let answers = agent_votes::answers(conn, &chat.id, &actor.key)?;
        if policy::tally(&voters, &answers).1 != Settled::Add {
            return Err(Failure::Policy);
        }
    }

    let bytes = unb64url(&held.bytes).ok_or(Failure::Policy)?;
    if key_package_ref(&bytes, &session.net.client.cell().host) != held.server_ref {
        return Err(Failure::Policy);
    }
    let package =
        session
            .mls
            .claimed_agent_package(&bytes, &session.identity, &actor.key, card_bytes)?;
    if actor.envelope.as_deref() != Some(package.leaf_node().credential().serialized_content()) {
        return Err(Failure::Policy);
    }
    Ok(Some((
        Change {
            adds: vec![(package, held.server_ref.clone())],
            agent_cards: vec![card_bytes.to_vec()],
            ..Change::default()
        },
        vec![held.server_ref.clone()],
    )))
}

pub(crate) fn recheck(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
    id: &str,
    package: &AgentPackage,
    bytes: &[u8],
) -> Result<(), Failure> {
    let Some((change, _)) = admission(session, chat, group, id, package, bytes)? else {
        return Err(Failure::Policy);
    };
    let (exact, _) = change.adds.first().ok_or(Failure::Policy)?;
    let subject = exact
        .leaf_node()
        .signature_key()
        .as_slice()
        .try_into()
        .map_err(|_| Failure::Mls)?;
    let pending = group.pending_commit().ok_or(Failure::Mls)?;
    if mls::card_bytes(pending.group_context().extensions(), subject)? != Some(bytes) {
        return Err(Failure::Policy);
    }
    let mut staged = pending.add_proposals();
    let proposed = staged.next().ok_or(Failure::Policy)?;
    let actual = proposed.add_proposal().key_package();
    if staged.next().is_some()
        || actual.tls_serialize_detached().map_err(|_| Failure::Mls)?
            != exact.tls_serialize_detached().map_err(|_| Failure::Mls)?
    {
        return Err(Failure::Policy);
    }
    Ok(())
}
