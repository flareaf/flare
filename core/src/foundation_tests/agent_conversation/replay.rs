//! Proposal replay across epochs does not transfer the claimed package or
//! the authority to queue an admission (envelopes.md E4; wireframes 4.6–4.8).

use super::{Cell, Registered, composer_for, direct, drain_to, paired};
use crate::foundation_tests::own_group;
use crate::outcome::{AddAgent, AgentConsentOutcome, ChatAgents, Composer, UpdateKeys};
use crate::store::agent_votes;
use crate::{Core, member_id};

#[tokio::test]
async fn agent_conversation_only_the_origin_can_settle_after_the_proposal_replays() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let laptop = Registered::sibling(&cell, &sponsor).await;
    own_group::admit(&sponsor.core, &laptop.core).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let (group_id, chat) = direct(&sponsor, &peer, Some(&laptop), false).await;
    let laptop_chat = laptop.chat(&group_id).await;
    let peer_chat = peer.chat(&group_id).await;
    let host = paired(&cell, &sponsor.core, vec![chat.clone()]).await;
    let agent = member_id(&host.key);
    assert_eq!(
        sponsor.core.add_agent(&chat, &host.id).await,
        AddAgent::Proposed
    );
    drain_to(&sponsor.core, &laptop.core).await;
    peer.core.drain().await.unwrap();
    let initial = binding(&sponsor.core, &chat, &host.key).await;
    assert_eq!(
        binding(&laptop.core, &laptop_chat, &host.key).await,
        initial
    );

    assert_eq!(peer.core.update_keys(&peer_chat).await, UpdateKeys::Queued);
    sponsor.core.drain().await.unwrap();
    drain_to(&sponsor.core, &laptop.core).await;
    peer.core.drain().await.unwrap();
    let replay = binding(&sponsor.core, &chat, &host.key).await;
    assert_eq!(replay.epoch, initial.epoch + 1);
    assert_eq!(replay.package_digest, initial.package_digest);
    assert_eq!(replay.proposer, sponsor.subject);
    assert_eq!(binding(&laptop.core, &laptop_chat, &host.key).await, replay);
    let ChatAgents::List { agents } = peer.core.chat_agents(&peer_chat).await else {
        panic!("replayed question")
    };
    assert_eq!(agents.len(), 1);

    assert_eq!(
        peer.core.agent_consent(&peer_chat, &agent, true).await,
        AgentConsentOutcome::Sent
    );
    drain_to(&peer.core, &laptop.core).await;
    laptop.core.flush().await.unwrap();
    assert!(
        !host
            .mailbox()
            .await
            .iter()
            .any(|item| item.kind == crate::net::mailbox::Kind::Welcome)
    );
    sponsor.core.drain().await.unwrap();
    drain_to(&sponsor.core, &peer.core).await;
    assert_eq!(
        host.mailbox()
            .await
            .iter()
            .filter(|item| item.kind == crate::net::mailbox::Kind::Welcome)
            .count(),
        1
    );
}

#[tokio::test]
async fn agent_conversation_a_refused_proposal_stops_asking_on_both_devices() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let (group, chat) = direct(&sponsor, &peer, None, false).await;
    let peer_chat = peer.chat(&group).await;
    let host = paired(&cell, &sponsor.core, vec![chat.clone()]).await;
    assert_eq!(
        sponsor.core.add_agent(&chat, &host.id).await,
        AddAgent::Proposed
    );
    drain_to(&sponsor.core, &peer.core).await;
    let member = member_id(&host.key);
    assert!(matches!(peer.core.chat_agents(&peer_chat).await,
            ChatAgents::List { agents } if agents.iter().any(|agent| agent.can_vote)));
    assert_eq!(
        peer.core.agent_consent(&peer_chat, &member, false).await,
        AgentConsentOutcome::Sent,
    );
    drain_to(&peer.core, &sponsor.core).await;
    for (client, id) in [(&sponsor.core, &chat), (&peer.core, &peer_chat)] {
        assert!(matches!(client.chat_agents(id).await,
                ChatAgents::List { agents } if agents.is_empty()));
        assert_eq!(composer_for(client, id).await.composer, Composer::Open);
    }
    assert!(
        host.mailbox()
            .await
            .iter()
            .all(|item| { item.kind != crate::net::mailbox::Kind::Welcome })
    );
}

async fn binding(core: &Core, chat: &str, key: &[u8; 32]) -> agent_votes::Binding {
    core.with_session(|session| {
        Ok(agent_votes::get(session.store.conn(), chat, key)?
            .unwrap()
            .binding)
    })
    .await
    .unwrap()
}
