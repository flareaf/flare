//! Disappearing-message agent removal follows the authenticated MLS order
//! (ARCHITECTURE.md §6, §8; wireframe 2.9).

use super::*;
use crate::outcome::{RemoveAgents, SetTimer};

#[tokio::test]
async fn a_timer_is_delivered_after_the_selected_agent_is_removed() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let person = verified_peer(&sponsor, &peer).await;
    let room = named(&sponsor.core, &person, "Launch crew").await;
    let delivery_id = sponsor
        .core
        .with_session(|session| {
            Ok(chats::by_id(session.store.conn(), &room)?
                .unwrap()
                .group_id
                .unwrap())
        })
        .await
        .unwrap();
    drain_to(&sponsor.core, &peer.core).await;
    let host = paired(&cell, &sponsor.core, vec![room.clone()]).await;
    assert_eq!(
        sponsor.core.add_agent(&room, &host.id).await,
        AddAgent::Queued
    );
    drain_to(&sponsor.core, &peer.core).await;
    let member = member_id(&host.key);
    let ChatAgents::List { agents } = sponsor.core.chat_agents(&room).await else {
        panic!("missing authorized roster");
    };
    assert!(
        agents
            .iter()
            .any(|item| item.present && item.badge.member_id == member)
    );
    assert_eq!(
        sponsor.core.remove_agents(&room, &[member]).await,
        RemoveAgents::Queued
    );
    assert!(
        matches!(sponsor.core.chat_agents(&room).await, ChatAgents::List { agents } if agents.iter().any(|item| item.present))
    );
    drain_to(&sponsor.core, &peer.core).await;
    assert!(!has_agent(&peer.group(&delivery_id).await, &host.key));
    assert!(
        matches!(sponsor.core.chat_agents(&room).await, ChatAgents::List { agents } if agents.iter().all(|item| !item.present))
    );

    let seconds = 604_800;
    assert!(
        matches!(sponsor.core.set_timer(&room, Some(seconds)).await, SetTimer::Ok { chat } if chat.timer == Some(seconds))
    );
    drain_to(&sponsor.core, &peer.core).await;
    let peer_room = peer.chat(&delivery_id).await;
    let Messages::Ok { chat, messages, .. } = peer.core.messages(&peer_room, None, None).await
    else {
        panic!("missing peer timeline");
    };
    assert_eq!(chat.timer, Some(seconds));
    let removal = messages
        .iter()
        .position(|row| matches!(row.system.as_deref(), Some(SystemLine::AgentRemoved { .. })))
        .unwrap();
    let timer = messages
        .iter()
        .position(|row| {
            matches!(
                row.system.as_deref(),
                Some(SystemLine::TimerSet {
                    seconds: Some(604_800),
                    ..
                })
            )
        })
        .unwrap();
    assert!(removal < timer);
}
