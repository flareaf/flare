//! Sponsor-side add: claim only after checking scope and current policy
//! (ARCHITECTURE.md §6; envelopes.md E4; wireframes 4.5–4.8).

mod build;
pub(crate) use build::{admission, recheck};

use std::sync::Arc;

use openmls::prelude::MlsGroup;

use super::chat::AgentPackage;
use super::outcome::AddAgent;
use super::policy::{self, AddPath};
use crate::agent_card;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, sha256, unb64url};
use crate::credential::Kind;
use crate::engine::Core;
use crate::groups::{
    build::{MAX_REFS, fits},
    claim::ClaimReply,
    signed_claim,
};
use crate::mls::{self, group_state};
use crate::net::NetError;
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Session};
use crate::store::{
    StoreError, agent_votes, agents, chats,
    chats::{Chat, ChatState},
    outbox,
};
use crate::sync::commit::CommitIntent;
use crate::tokens::key_package_ref;

impl Core {
    pub async fn add_agent(&self, chat_id: &str, id: &str) -> AddAgent {
        let outcome = match self.add_scoped_agent(chat_id, id).await {
            Ok((outcome, line)) => {
                if let Some(line) = line {
                    self.emit(line);
                }
                outcome
            }
            Err(Failure::Net(NetError::Unreachable)) => AddAgent::Unreachable,
            Err(Failure::Policy) => AddAgent::NotAllowed,
            Err(_) => AddAgent::Failed,
        };
        if matches!(outcome, AddAgent::Queued | AddAgent::Proposed) {
            self.inner.wake.notify_one();
            self.emit(Event::MembersChanged {
                chat_id: chat_id.to_owned(),
            });
        }
        outcome
    }

    async fn add_scoped_agent(
        &self,
        chat_id: &str,
        id: &str,
    ) -> Result<(AddAgent, Option<Event>), Failure> {
        // Other own claims spend a ticket for this agent too. Hold the same
        // admission turn while fetching the exact ticket, not the session lock.
        let _turn = self.inner.own_admission.lock().await;
        let plan = self
            .with_session(|session| {
                Ok(preflight(session, chat_id, id)?.map(|_| Arc::clone(&session.net)))
            })
            .await?;
        let net = match plan {
            Ok(net) => net,
            Err(outcome) => return Ok((outcome, None)),
        };
        let claim = signed_claim(&net).await?;
        self.with_session(|session| {
            if !Arc::ptr_eq(&net, &session.net) || !session.net.registered() {
                return Err(Failure::State);
            }
            let plan = match preflight(session, chat_id, id)? {
                Ok(plan) => plan,
                Err(outcome) => return Ok((outcome, None)),
            };
            queue(session, plan, claim)
        })
        .await
    }
}

struct Plan {
    chat: Chat,
    group: MlsGroup,
    actor: agents::StoredAgent,
    path: AddPath,
}

fn preflight(
    session: &Session,
    chat_id: &str,
    id: &str,
) -> Result<Result<Plan, AddAgent>, Failure> {
    let conn = session.store.conn();
    let Some(chat) = chats::by_id(conn, chat_id)?
        .filter(|chat| chat.state == ChatState::Active && chat.group_id.is_some())
    else {
        return Ok(Err(AddAgent::NoSuchChat));
    };
    let Some(actor) = agents::by_id(conn, id)?
        .filter(|actor| actor.state != agents::State::Revoked && actor.expires_at > unix_seconds())
    else {
        return Ok(Err(AddAgent::NoSuchAgent));
    };
    let Some(group) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(MlsGroup::is_active)
    else {
        return Ok(Err(AddAgent::NoSuchChat));
    };
    if mls::is_legacy(&group)?
        || group
            .treesync()
            .full_leaves()
            .any(|(_, leaf)| !mls::supports_agents(leaf))
    {
        return Ok(Err(AddAgent::Outdated));
    }
    let state = group_state(&group);
    let Some(card) = actor
        .card
        .as_deref()
        .and_then(|bytes| agent_card::verify(bytes).ok())
        .filter(|card| card.agent_key() == Ok(actor.key) && card.expires_at > unix_seconds())
    else {
        return Ok(Err(AddAgent::NoSuchAgent));
    };
    let path = match policy::may_add(state.as_ref(), &chat, &card, &session.identity) {
        Ok(path) => path,
        Err(outcome) => return Ok(Err(outcome)),
    };
    let mut count = 0;
    let mut agents = 0;
    let mut peer_present = false;
    for entry in mls::members(&group) {
        let (_, member) = entry?;
        count += 1;
        if member.kind == Kind::Agent {
            agents += 1;
            if member.subject_key == actor.key {
                return Ok(Err(AddAgent::Added));
            }
        } else if chat.peer_identity.as_deref() == Some(member.identity.as_slice()) {
            peer_present = true;
        }
    }
    if chat.kind == ChatKind::Person && !peer_present {
        return Ok(Err(AddAgent::NotAllowed));
    }
    if !fits(count, 1) || agents >= MAX_REFS {
        return Ok(Err(AddAgent::Full));
    }
    if outbox::has_pending_agent_add(conn, chat_id, id)? {
        return Ok(Err(AddAgent::Queued));
    }
    if let Some(existing) = agent_votes::get(conn, chat_id, &actor.key)?
        .filter(|row| row.binding.expires_at > unix_seconds())
    {
        match existing.state {
            agent_votes::State::Open => return Ok(Err(AddAgent::Proposed)),
            agent_votes::State::Adding => return Ok(Err(AddAgent::Queued)),
            _ => (),
        }
    }
    Ok(Ok(Plan {
        chat,
        group,
        actor,
        path,
    }))
}

/// The agent's package in a claim made by this account: signed for this
/// agent with its card, under its exact credential. `None` when none is.
pub(crate) fn agent_package(
    session: &Session,
    actor: &agents::StoredAgent,
    claim: ClaimReply,
) -> Result<Option<(AgentPackage, [u8; 32])>, Failure> {
    if claim.identity_key != b64url(&session.identity) {
        return Err(Failure::Policy);
    }
    let card = actor.card.as_deref().ok_or(Failure::Policy)?;
    let envelope = actor.envelope.as_deref().ok_or(Failure::Policy)?;
    let host = &session.net.client.cell().host;
    Ok(claim.key_packages.into_iter().find_map(|text| {
        let bytes = unb64url(&text)?;
        let public = session
            .mls
            .claimed_agent_package(&bytes, &session.identity, &actor.key, card)
            .ok()?;
        if public.leaf_node().credential().serialized_content() != envelope {
            return None;
        }
        let reference = key_package_ref(&bytes, host);
        Some((
            AgentPackage {
                bytes: text,
                server_ref: reference,
            },
            sha256(&bytes),
        ))
    }))
}

fn queue(
    session: &mut Session,
    plan: Plan,
    claim: ClaimReply,
) -> Result<(AddAgent, Option<Event>), Failure> {
    let Some((package, package_digest)) = agent_package(session, &plan.actor, claim)? else {
        return Ok((AddAgent::NoPackage, None));
    };
    let card = plan.actor.card.as_deref().ok_or(Failure::Policy)?;
    let envelope = plan.actor.envelope.as_deref().ok_or(Failure::Policy)?;
    let now = unix_seconds();
    let chat_id = &plan.chat.id;
    if plan.path == AddPath::CommitNow {
        let intent = CommitIntent::AddAgent {
            agent_id: plan.actor.id,
            package,
            card: card.to_vec(),
        };
        session.save(|tx| outbox::queue_intent(tx, chat_id, &intent, now))?;
        return Ok((AddAgent::Queued, None));
    }

    let proof = crate::credential::verify(envelope).map_err(|_| Failure::Policy)?;
    let binding = agent_votes::Binding {
        agent_key: plan.actor.key,
        sponsor: session.identity,
        proposer: session.net.subject_key(),
        package_digest,
        expires_at: proof.not_after.ok_or(Failure::Policy)?,
        epoch: plan.group.epoch().as_u64(),
    };
    let state = group_state(&plan.group);
    let people = super::vote_intent::people(&plan.group, state.as_ref())?;
    let me = session.identity;
    session.save(|tx| {
        if !agent_votes::propose(tx, chat_id, &binding, Some(&package))?
            || !agent_votes::attach_card(tx, chat_id, &binding, card)?
        {
            return Err(StoreError::Db);
        }
        let held = agent_votes::get(tx, chat_id, &binding.agent_key)?.ok_or(StoreError::Db)?;
        if super::vote_intent::settle(tx, &plan.chat, &held, &people, &binding.proposer)? {
            return Ok((AddAgent::Queued, None));
        }
        if agent_votes::get(tx, chat_id, &binding.agent_key)?
            .is_some_and(|held| held.state == agent_votes::State::Open)
        {
            super::offers::queue(tx, chat_id, &binding, &package, card)?;
            let verified = agent_card::verify(card).map_err(|_| StoreError::Db)?;
            let line = super::timeline::proposed(&verified, me)?;
            let event =
                crate::groups::apply::system_events(tx, chat_id, &me, [line], unix_millis())?;
            return Ok((AddAgent::Proposed, event));
        }
        Ok((AddAgent::Refused, None))
    })
}
