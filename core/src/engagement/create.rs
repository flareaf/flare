//! The sponsor confirms an agent's request on one device, which signs the
//! lander and the grant with the identity key, makes the room under the
//! group id the grant names, registers it and its seat at the cell, and adds
//! the agent (docs/guidelines/agents.md A8, A9; docs/guidelines/envelopes.md
//! E4, E7–E9; docs/guidelines/keys.md K13; docs/guidelines/delivery.md D15).
//! The bundle, the agent's setting and the link follow from refresh.rs once
//! the room has moved past each step.

use std::sync::Arc;

use ed25519_dalek::SigningKey;

use super::outcome::{ConfirmEngagement, EngagementEdits};
use super::sponsor::checked;
use super::{EngagementToken, Grant, Lander, LanderAi, lander_digest, link, seat};
use crate::agent_card::{self, AgentCard, Role};
use crate::agents::AgentPackage;
use crate::agents::add::agent_package;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, random};
use crate::content::EngagementRequest;
use crate::engine::Core;
use crate::groups::apply;
use crate::groups::claim::ClaimReply;
use crate::groups::create::{creation_key, register};
use crate::groups::signed_claim;
use crate::mls::{AgentPolicy, EngagementState, GroupState};
use crate::net::NetError;
use crate::net::engagements as cell;
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Net, Session};
use crate::store::engagements::{self, Held, RequestState, Role as Holder};
use crate::store::{agents, chats, members, messages, outbox};
use crate::sync::commit::CommitIntent;
use crate::text::clean_name;
use crate::tokens::{delivery_token_hash, key_package_ref};

const DAY: u64 = 86_400;

struct Plan {
    request_id: String,
    body: EngagementRequest,
    actor: agents::StoredAgent,
    card: AgentCard,
    name: String,
    identity: [u8; 32],
    server: String,
    cell_host: String,
    net: Arc<Net>,
}

/// What the confirm device signs and chooses, before the cell is involved.
struct Made {
    mls_id: [u8; 16],
    secret: [u8; 32],
    key: [u8; 32],
    lander: Vec<u8>,
    state: EngagementState,
    expires_at: u64,
    closes_at: u64,
}

impl Core {
    /// Builds the room for a pending request, on this device only. The
    /// edits replace what the agent proposed; nothing the agent sent signs.
    /// Anything short of `Started` leaves the request pending to try again.
    pub async fn confirm_engagement(
        &self,
        request_id: &str,
        edits: EngagementEdits,
    ) -> ConfirmEngagement {
        confirmed(self.build_engagement(request_id, edits, None).await)
    }

    /// As `confirm_engagement`, with the claim the cell would have answered.
    #[cfg(test)]
    pub(crate) async fn confirm_engagement_claimed(
        &self,
        request_id: &str,
        edits: EngagementEdits,
        claim: ClaimReply,
    ) -> ConfirmEngagement {
        confirmed(self.build_engagement(request_id, edits, Some(claim)).await)
    }

    async fn build_engagement(
        &self,
        request_id: &str,
        edits: EngagementEdits,
        claim: Option<ClaimReply>,
    ) -> Result<ConfirmEngagement, Failure> {
        // Other own claims spend a ticket for this agent too (add.rs).
        let _turn = self.inner.own_admission.lock().await;
        let plan = match self
            .with_session(|session| plan(session, request_id, edits))
            .await?
        {
            Ok(plan) => plan,
            Err(outcome) => return Ok(outcome),
        };
        // The agent's package first: without one nothing is built.
        let claim = match claim {
            Some(claim) => claim,
            None => signed_claim(&plan.net).await?,
        };
        let Some((package, _)) = self
            .with_session(|session| agent_package(session, &plan.actor, claim))
            .await?
        else {
            return Ok(ConfirmEngagement::NoPackage);
        };
        let vault = self
            .read_vault()
            .await
            .map_err(|_| Failure::State)?
            .ok_or(Failure::State)?;
        if vault.identity.verifying_key().to_bytes() != plan.identity {
            return Err(Failure::State);
        }
        let Some(made) = sign(&vault.identity, &plan) else {
            return Ok(ConfirmEngagement::Invalid);
        };
        let (chat_id, member_ref, token_hash) = self
            .with_session(|session| open_room(session, &plan, &made))
            .await?;
        let net = &plan.net;
        let registered = async {
            let group_id = register(net, &creation_key(), &member_ref, &token_hash).await?;
            let hash = EngagementToken {
                selector: String::new(),
                host: plan.cell_host.clone(),
                secret: made.secret,
            }
            .secret_hash();
            let recipient = plan.body.recipient.as_deref();
            let selector = cell::create(net, &group_id, hash, recipient, made.expires_at).await?;
            Ok::<_, Failure>((group_id, selector))
        };
        let (group_id, selector) = match registered.await {
            Ok(registered) => registered,
            Err(failure) => {
                self.discard_unregistered(net, &chat_id).await?;
                return Err(failure);
            }
        };
        let token = EngagementToken {
            selector,
            host: plan.cell_host.clone(),
            secret: made.secret,
        };
        let built = (chat_id.as_str(), group_id.as_str(), package);
        let events = match self
            .with_session(|session| expose(session, &plan, &made, built, &token))
            .await
        {
            Ok(events) => events,
            Err(failure) => {
                // No seat outlives a room that never became a chat.
                let _ = cell::withdraw(net, &token.selector).await;
                self.discard_unregistered(net, &chat_id).await?;
                return Err(failure);
            }
        };
        for event in events {
            self.emit(event);
        }
        self.wake_own_admission_for_chat();
        self.inner.wake.notify_one();
        Ok(ConfirmEngagement::Started {
            link: link(&plan.server, &token, &made.key),
            chat_id,
        })
    }
}

fn confirmed(result: Result<ConfirmEngagement, Failure>) -> ConfirmEngagement {
    match result {
        Ok(outcome) => outcome,
        Err(Failure::Net(NetError::Unreachable)) => ConfirmEngagement::Unreachable,
        Err(_) => ConfirmEngagement::Failed,
    }
}

fn plan(
    session: &Session,
    request_id: &str,
    edits: EngagementEdits,
) -> Result<Result<Plan, ConfirmEngagement>, Failure> {
    let conn = session.store.conn();
    if session.agent.is_some() || !session.net.registered() {
        return Err(Failure::State);
    }
    let Some(request) = engagements::request(conn, request_id)?
        .filter(|request| request.state == RequestState::Pending)
    else {
        return Ok(Err(ConfirmEngagement::Gone));
    };
    let Some(body) = checked(EngagementRequest {
        title: edits.title,
        purpose: edits.purpose,
        opener: edits.opener,
        reply_without_asking: edits.reply_without_asking,
        ..request.body
    }) else {
        return Ok(Err(ConfirmEngagement::Invalid));
    };
    let now = unix_seconds();
    let Some((agent, card)) = agents::by_id(conn, &request.agent_id)?
        .filter(|agent| agent.state == agents::State::Active && agent.expires_at > now)
        .and_then(|agent| {
            let card = agent_card::verify(agent.card.as_deref()?).ok()?;
            (card.agent_key() == Ok(agent.key) && card.allows(Role::Send)).then_some((agent, card))
        })
    else {
        return Ok(Err(ConfirmEngagement::Gone));
    };
    let account = session.account()?;
    Ok(Ok(Plan {
        request_id: request_id.to_owned(),
        body,
        actor: agent,
        card,
        name: account.name,
        identity: session.identity,
        server: account.server.unwrap_or_else(|| account.cell_host.clone()),
        cell_host: account.cell_host,
        net: Arc::clone(&session.net),
    }))
}

/// The lander and the grant, signed by the identity key (E8, A8). The
/// invite lasts the room's lifetime; the grant ends a lifetime after that.
fn sign(identity: &SigningKey, plan: &Plan) -> Option<Made> {
    let mls_id = random::<16>();
    let secret = random::<32>();
    let days = u64::from(plan.body.lifetime_days) * DAY;
    let expires_at = unix_seconds() + days;
    let closes_at = expires_at + days;
    let sponsor = b64url(&plan.identity);
    let lander = Lander {
        v: 1,
        sponsor: sponsor.clone(),
        sponsor_name: plan.name.clone(),
        agent_key: plan.card.agent_key.clone(),
        agent_label: plan.card.label.clone(),
        ai: LanderAi {
            name: plan.card.ai.name.clone(),
            vendor: plan.card.ai.vendor.clone(),
        },
        title: plan.body.title.clone(),
        purpose: plan.body.purpose.clone(),
        opener: plan.body.opener.clone(),
        opener_format: plan.body.opener_format,
        recipient: plan.body.recipient.clone(),
        expires_at,
        lifetime_days: plan.body.lifetime_days,
    };
    let lander = super::sign_lander(identity, &lander).ok()?;
    let grant = Grant {
        v: 1,
        agent_key: plan.card.agent_key.clone(),
        sponsor,
        group: b64url(&mls_id),
        roles: plan.card.roles.clone(),
        closes_at,
    };
    let grant = super::sign_grant(identity, &grant).ok()?;
    Some(Made {
        mls_id,
        secret,
        key: random::<32>(),
        state: EngagementState {
            grant: b64url(&grant),
            seat: b64url(&seat(&secret)),
            lander_digest: b64url(&lander_digest(&lander)),
            closed: false,
        },
        lander,
        expires_at,
        closes_at,
    })
}

/// Epoch zero, with a hidden chat until the cell has registered it.
fn open_room(
    session: &mut Session,
    plan: &Plan,
    made: &Made,
) -> Result<(String, String, String), Failure> {
    let account = session.account()?;
    let member_ref = key_package_ref(&random::<32>(), &account.cell_host);
    let name = clean_name(&plan.body.title).ok_or(Failure::Policy)?;
    let mut state = GroupState::new(&name, &plan.identity, 2);
    state.agents = AgentPolicy::Allow;
    state.engagement = Some(made.state.clone());
    let made_room = (|| {
        let group = session
            .mls
            .create_engagement_room(&made.mls_id, &state, &member_ref)?;
        let token_hash = delivery_token_hash(&session.mls.token(&group)?);
        let chat_id = new_id();
        session.save(|tx| {
            chats::insert(
                tx,
                &chats::NewChat {
                    id: &chat_id,
                    group_id: None,
                    mls_group_id: &made.mls_id,
                    peer_identity: None,
                    name_from_invite: None,
                    kind: ChatKind::Group,
                },
                unix_millis(),
            )?;
            engagements::remember_room(tx, &made.mls_id, &made.state)
        })?;
        Ok::<_, Failure>((chat_id, token_hash))
    })();
    match made_room {
        Ok((chat_id, token_hash)) => Ok((chat_id, member_ref, token_hash)),
        Err(failure) => {
            session.discard();
            Err(failure)
        }
    }
}

/// The registered room becomes a chat with the agent's Add queued, in one
/// transaction; this device keeps the link and owes the agent its setting
/// and the link once it is in the room (refresh.rs).
fn expose(
    session: &mut Session,
    plan: &Plan,
    made: &Made,
    (chat_id, group_id, package): (&str, &str, AgentPackage),
    token: &EngagementToken,
) -> Result<Vec<Event>, Failure> {
    let intent = CommitIntent::AddAgent {
        agent_id: plan.actor.id.clone(),
        package,
        card: plan.actor.card.clone().ok_or(Failure::Policy)?,
    };
    let chat = chats::by_id(session.store.conn(), chat_id)?.ok_or(Failure::State)?;
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    let me = session.identity;
    let held = Held {
        mls_id: made.mls_id.to_vec(),
        room_chat_id: Some(chat_id.to_owned()),
        request_id: Some(plan.request_id.clone()),
        selector: token.selector.clone(),
        host: token.host.clone(),
        secret: made.secret,
        key: made.key,
        lander: Some(made.lander.clone()),
        seat_open: true,
        bundle_epoch: None,
        announce: true,
        opened_at: unix_seconds(),
        closes_at: made.closes_at,
    };
    session.save(|tx| {
        chats::set_group(tx, chat_id, group_id)?;
        let mut events = apply::refresh(tx, &me, &chat, &group, None, &[], None)?;
        let stored = messages::system_line(
            tx,
            chat_id,
            messages::System::GroupCreated {
                by: me,
                name: clean_name(&plan.body.title).unwrap_or_default(),
            },
            unix_millis(),
        )?;
        let names = members::names(tx, chat_id)?;
        events.push(Event::MessagesChanged {
            chat_id: chat_id.to_owned(),
            messages: vec![crate::chats::message(&stored, &names, &me)],
        });
        engagements::insert(tx, &held, Holder::Sponsor)?;
        outbox::queue_intent(tx, chat_id, &intent, unix_seconds())?;
        events.push(Event::MembersChanged {
            chat_id: chat_id.to_owned(),
        });
        engagements::settle_request(
            tx,
            &plan.request_id,
            &[RequestState::Pending],
            RequestState::Confirmed,
            Some(&plan.body),
        )?;
        events.push(Event::NeedsYouChanged);
        events.push(Event::EngagementsChanged);
        Ok(events)
    })
}
