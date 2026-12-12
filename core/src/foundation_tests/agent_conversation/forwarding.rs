//! Forbidding rooms keep a forward out of destinations that admit software
//! before the queued copy is sent (ARCHITECTURE.md D10, §6; Q14).

use super::*;
use crate::outcome::{Forward, ForwardTargets};

#[tokio::test]
async fn a_restricted_forward_cannot_follow_an_agent_admission() {
    let cell = Cell::start().await;
    let sponsor = Registered::original(&cell, "Ana", false).await;
    let peer = Registered::original(&cell, "Ben", false).await;
    let member = verified_peer(&sponsor, &peer).await;
    let source = named(&sponsor.core, &member, "Family").await;
    let dest = named(&sponsor.core, &member, "With software").await;
    assert_eq!(
        sponsor
            .core
            .set_group_settings(
                &source,
                GroupSettings {
                    agent_policy: Some(crate::mls::AgentPolicy::Forbid),
                    ..GroupSettings::default()
                }
            )
            .await,
        GroupChange::Done,
    );
    drain_to(&sponsor.core, &peer.core).await;
    let host = paired(&cell, &sponsor.core, vec![dest.clone()]).await;
    assert_eq!(
        sponsor.core.add_agent(&dest, &host.id).await,
        AddAgent::Queued
    );
    let Send::Queued { message } = sponsor
        .core
        .send(&source, "From the family room".into())
        .await
    else {
        panic!("source text was not queued")
    };
    assert_eq!(
        sponsor
            .core
            .forward(&source, &message.id, std::slice::from_ref(&dest))
            .await,
        Forward::Sent { count: 1 },
        "the destination was still people-only when the copy was queued",
    );
    drain_to(&sponsor.core, &peer.core).await;
    let Messages::Ok { messages, .. } = sponsor.core.messages(&dest, None, None).await else {
        panic!("missing destination")
    };
    assert!(
        messages
            .iter()
            .any(|text| text.forwarded && text.state == MessageState::Failed)
    );
    let ForwardTargets::Ok { targets } = sponsor.core.forward_targets(&source, &message.id).await
    else {
        panic!("missing targets")
    };
    assert!(
        targets.iter().any(|target| {
            target.chat.id == dest && !target.allowed && target.agents == [LABEL]
        })
    );
    let allowed = targets
        .into_iter()
        .find(|target| target.allowed)
        .unwrap()
        .chat
        .id;
    assert_eq!(
        sponsor
            .core
            .forward(&source, &message.id, &[allowed.clone(), dest.clone()])
            .await,
        Forward::NotAllowed { chat_id: dest },
    );
    let Messages::Ok { messages, .. } = sponsor.core.messages(&allowed, None, None).await else {
        panic!("missing people-only destination")
    };
    assert!(messages.iter().all(|message| !message.forwarded));
}
