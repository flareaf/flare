//! Scoped agent admission through Core, not manually inserted memberships
//! (ARCHITECTURE.md §6; E4; wireframes 4.5–4.9, Q9, Q10, Q21, Q31).

#[path = "agent_conversation/forwarding.rs"]
mod forwarding;
#[path = "agent_conversation/replay.rs"]
mod replay;
#[path = "agent_conversation/timer.rs"]
mod timer;

use super::agent_host::{ClaimedHost, HostPairing, LABEL, MODEL, VENDOR};
use super::fixture::verified_peer;
use super::{Cell, Registered, direct};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id};
use crate::content::{AgentOffer, Body, Envelope};
use crate::outcome::{
    AddAgent, AgentConsentOutcome, Agents, AiLine, ChatAgents, Chats, Composer, Consent,
    CreateGroup, DecidePairing, FindPairing, GroupChange, GroupSettings, MessageState, Messages,
    PairingDecision, PairingDetails, Roles, Scope, Send, SystemLine,
};
use crate::store::{agent_votes, chats, outbox};
use crate::support::people::has_message;
use crate::{Core, member_id};

#[tokio::test]
async fn agent_conversation_person_direct_votes_then_holds_and_releases_the_exact_send() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let (group_id, chat) = direct(&sponsor, &peer, None, false).await;
    let peer_chat = peer.chat(&group_id).await;
    let initial = sponsor.group(&group_id).await;
    let group_name = initial.group_id().as_slice().to_vec();
    let host = paired(&cell, &sponsor.core, vec![chat.clone()]).await;
    let agent = member_id(&host.key);

    // Even the correct sponsor and signed card cannot open a vote without
    // the recipient first authenticating that precise MLS Add proposal.
    let unbound = Envelope::new(
        new_id(),
        unix_millis(),
        Body::AgentOffer(AgentOffer {
            agent: b64url(&host.key),
            package_digest: b64url(&[7; 32]),
            card: b64url(&host.card),
            epoch: initial.epoch().as_u64(),
        }),
    );
    sponsor
        .core
        .with_session(|session| {
            session.save(|tx| outbox::queue_control(tx, &chat, &unbound, unix_seconds()))
        })
        .await
        .unwrap();
    drain_to(&sponsor.core, &peer.core).await;
    assert!(
        matches!(peer.core.chat_agents(&peer_chat).await, ChatAgents::List { agents } if agents.is_empty())
    );

    assert_eq!(
        sponsor.core.add_agent(&chat, &host.id).await,
        AddAgent::Proposed
    );
    drain_to(&sponsor.core, &peer.core).await;
    for (client, id) in [
        (&sponsor.core, chat.as_str()),
        (&peer.core, peer_chat.as_str()),
    ] {
        let Messages::Ok { messages, .. } = client.messages(id, None, Some(30)).await else {
            panic!("proposal timeline");
        };
        assert_eq!(
            messages
                .iter()
                .filter(|message| {
                    matches!(message.system.as_deref(), Some(SystemLine::AgentProposed { agent: named, .. })
                    if named.id == agent)
                })
                .count(),
            1
        );
    }
    assert!(
        host.mailbox()
            .await
            .iter()
            .all(|item| item.kind != crate::net::mailbox::Kind::Welcome)
    );
    let ChatAgents::List { agents } = peer.core.chat_agents(&peer_chat).await else {
        panic!("the disclosed direct proposal was not available");
    };
    let [offered] = agents.as_slice() else {
        panic!("exactly one scoped proposal")
    };
    assert_eq!(offered.badge.member_id, agent);
    assert_eq!(offered.badge.label, LABEL);
    assert!(!offered.present);
    assert!(offered.can_vote);
    assert!(!offered.can_remove);
    assert_eq!(offered.joined_at, None);
    assert_eq!(
        (offered.tally.allow, offered.tally.voters, offered.mine),
        (0, 1, Consent::NotYet)
    );

    assert_eq!(
        peer.core.agent_consent(&peer_chat, &agent, true).await,
        AgentConsentOutcome::Sent
    );
    drain_to(&peer.core, &sponsor.core).await;
    drain_to(&sponsor.core, &peer.core).await;
    let shared = peer.group(&group_id).await;
    assert_eq!(shared.group_id().as_slice(), group_name);
    assert_eq!(peer.chat(&group_id).await, peer_chat);
    assert!(has_agent(&shared, &host.key));
    let welcomes = host.mailbox().await;
    let welcome = welcomes
        .iter()
        .find(|item| item.kind == crate::net::mailbox::Kind::Welcome)
        .unwrap();
    assert_eq!(welcome.group_id.as_deref(), Some(group_id.as_str()));
    let (host_group, humans, state) = host.mls.join(&welcome.bytes, None).unwrap();
    assert!(state.is_none());
    assert_eq!(humans.len(), 2);
    assert_eq!(host_group.group_id().as_slice(), group_name);

    assert_eq!(
        peer.core.agent_consent(&peer_chat, &agent, false).await,
        AgentConsentOutcome::Sent
    );
    drain_to(&peer.core, &sponsor.core).await;
    let ChatAgents::List { agents } = peer.core.chat_agents(&peer_chat).await else {
        panic!("agent list")
    };
    assert_eq!(
        (agents[0].present, agents[0].mine),
        (true, Consent::Refused)
    );
    assert!(!agents[0].can_vote);
    assert!(
        agents[0].can_remove,
        "either human may remove an agent in a direct chat"
    );
    assert!(
        agents[0].joined_at.is_some(),
        "a live admission records its local time"
    );
    let ChatSummaryState { composer } = composer_for(&peer.core, &peer_chat).await;
    assert_eq!(
        composer,
        Composer::NeedsConsent {
            agents: vec![agent.clone()]
        }
    );

    const TEXT: &str = "My own device holds this until I allow the AI";
    assert!(matches!(
        peer.core.send(&peer_chat, TEXT.into()).await,
        Send::Queued { .. }
    ));
    // Queue another consent behind the held message. It still leaves and
    // updates the other person's vote version without releasing the text.
    let before = vote_time(&sponsor.core, &chat, &host.key, &peer.identity).await;
    assert_eq!(
        peer.core.agent_consent(&peer_chat, &agent, false).await,
        AgentConsentOutcome::Sent
    );
    drain_to(&peer.core, &sponsor.core).await;
    assert!(vote_time(&sponsor.core, &chat, &host.key, &peer.identity).await > before);
    has_message(&peer.core, &peer_chat, TEXT, MessageState::Sending).await;

    assert_eq!(
        peer.core.agent_consent(&peer_chat, &agent, true).await,
        AgentConsentOutcome::Sent
    );
    drain_to(&peer.core, &sponsor.core).await;
    has_message(&sponsor.core, &chat, TEXT, MessageState::Received).await;
    assert_eq!(
        composer_for(&peer.core, &peer_chat).await.composer,
        Composer::Open
    );
}

#[tokio::test]
async fn agent_conversation_allow_admits_only_scoped_agent_and_forbid_removes_in_one_epoch() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let peer_id = verified_peer(&sponsor, &peer).await;
    let chat = named(&sponsor.core, &peer_id, "Scoped room").await;
    let outside = named(&sponsor.core, &peer_id, "Private room").await;
    let group_id = sponsor
        .core
        .with_session(|session| {
            Ok(chats::by_id(session.store.conn(), &chat)?
                .unwrap()
                .group_id
                .unwrap())
        })
        .await
        .unwrap();
    drain_to(&sponsor.core, &peer.core).await;
    let host = paired(&cell, &sponsor.core, vec![chat.clone()]).await;
    assert_eq!(
        sponsor.core.add_agent(&outside, &host.id).await,
        AddAgent::NotInCard
    );
    assert_eq!(
        sponsor.core.add_agent(&chat, &host.id).await,
        AddAgent::Queued
    );
    assert_eq!(
        sponsor.core.add_agent(&chat, &host.id).await,
        AddAgent::Queued
    );
    let pending = sponsor
        .core
        .with_session(|session| {
            Ok(outbox::due(session.store.conn(), unix_seconds())?
                .iter()
                .filter(|entry| entry.chat_id == chat && entry.kind == outbox::Kind::Commit)
                .count())
        })
        .await
        .unwrap();
    assert_eq!(
        pending, 1,
        "reopening admission cannot queue a second ticket"
    );
    drain_to(&sponsor.core, &peer.core).await;
    let before = peer.group(&group_id).await;
    assert!(has_agent(&before, &host.key));
    let epoch = before.epoch().as_u64();
    let peer_chat = peer.chat(&group_id).await;
    assert!(matches!(
        composer_for(&peer.core, &peer_chat).await.composer,
        Composer::NeedsConsent { .. }
    ));
    let policy = GroupSettings {
        agent_policy: Some(crate::mls::AgentPolicy::Forbid),
        ..GroupSettings::default()
    };
    assert_eq!(
        sponsor.core.set_group_settings(&chat, policy).await,
        GroupChange::Done
    );
    drain_to(&sponsor.core, &peer.core).await;
    let after = peer.group(&group_id).await;
    assert_eq!(after.epoch().as_u64(), epoch + 1);
    assert!(!has_agent(&after, &host.key));
    assert_eq!(
        crate::mls::group_state(&after).unwrap().agents,
        crate::mls::AgentPolicy::Forbid
    );
    assert_eq!(
        composer_for(&peer.core, &peer_chat).await.composer,
        Composer::Open
    );
    assert_eq!(
        sponsor.core.add_agent(&chat, &host.id).await,
        AddAgent::Forbidden
    );
    assert!(
        matches!(sponsor.core.agents().await, Agents::List { agents }
        if agents.iter().any(|agent| agent.agent_id == host.id && !agent.revoked))
    );
}

async fn paired(cell: &Cell, sponsor: &Core, chats: Vec<String>) -> ClaimedHost {
    paired_with_roles(
        cell,
        sponsor,
        chats,
        Roles {
            read: true,
            ..Roles::default()
        },
    )
    .await
}

pub(super) async fn paired_with_roles(
    cell: &Cell,
    sponsor: &Core,
    chats: Vec<String>,
    roles: Roles,
) -> ClaimedHost {
    let mut pairing = HostPairing::open(&cell.addr).await;
    assert_eq!(
        sponsor.find_pairing(&pairing.code).await,
        FindPairing::Found {
            pairing_id: pairing.id.clone()
        }
    );
    assert!(matches!(
        sponsor.answer_pairing(&pairing.id).await,
        crate::outcome::AnswerPairing::Answered
    ));
    let words = pairing.details().await;
    let PairingDetails::Ready { view } = sponsor.pairing_details(&pairing.id).await else {
        panic!("confirmed host")
    };
    assert!(view.check_words == words);
    let scope = Scope {
        label: LABEL.into(),
        ai: AiLine {
            name: MODEL.into(),
            vendor: VENDOR.into(),
        },
        roles,
        chats,
        days: 5,
    };
    assert!(matches!(
        sponsor
            .decide_pairing(&pairing.id, PairingDecision::Approve(scope))
            .await,
        DecidePairing::Approved { .. }
    ));
    let host = pairing.claim().await;
    host.publish().await;
    host
}

pub(super) async fn named(core: &Core, peer: &str, name: &str) -> String {
    let CreateGroup::Started { chat_id } = core.create_group(name, &[peer.to_owned()], false).await
    else {
        panic!("named group")
    };
    assert_eq!(
        core.set_group_settings(
            &chat_id,
            GroupSettings {
                agent_policy: Some(crate::mls::AgentPolicy::Allow),
                ..GroupSettings::default()
            }
        )
        .await,
        GroupChange::Done
    );
    core.flush().await.unwrap();
    chat_id
}

async fn drain_to(from: &Core, to: &Core) {
    from.flush().await.unwrap();
    to.drain().await.unwrap();
}

fn has_agent(group: &openmls::prelude::MlsGroup, key: &[u8; 32]) -> bool {
    crate::mls::members(group).any(|leaf| {
        let (_, leaf) = leaf.unwrap();
        leaf.kind == crate::credential::Kind::Agent && leaf.subject_key == *key
    })
}

struct ChatSummaryState {
    composer: Composer,
}

async fn composer_for(core: &Core, id: &str) -> ChatSummaryState {
    let Chats::Ok { chats } = core.chats().await else {
        panic!("local chats")
    };
    ChatSummaryState {
        composer: chats
            .into_iter()
            .find(|chat| chat.id == id)
            .unwrap()
            .composer,
    }
}

async fn vote_time(core: &Core, chat: &str, agent: &[u8; 32], voter: &[u8; 32]) -> u64 {
    core.with_session(|session| {
        Ok(agent_votes::next_answer_at(
            session.store.conn(),
            chat,
            agent,
            voter,
            1,
        )?)
    })
    .await
    .unwrap()
}
