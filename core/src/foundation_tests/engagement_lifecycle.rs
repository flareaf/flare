//! Task 06 real-cell journeys: a seat taken while sponsors sleep, messages
//! both ways, Done and close, and a closed room kept to read (agents.md
//! A8–A10; envelopes.md E7–E9; keys.md K13). Adversarial MLS cases live in
//! mls/engagement_tests.rs; these tests use the same sponsor rig as 04.

#[path = "engagement_lifecycle/endings.rs"]
mod endings;

use std::sync::{Arc, Mutex};

use super::Registered;
use super::engagement_sponsor::{Rig, confirm, request, rig};
use crate::Core;
use crate::Draft;
use crate::agents::host::HostSend;
use crate::engagement::{AcceptEngagement, CloseEngagement, EngagementDone, EngagementStage};
use crate::outcome::{Composer, GroupChange, Messages, React, Send, SystemLine};
use crate::store::{chats, engagements};
use crate::support::{Cell, eventually};

async fn room_id(core: &Core, mls_id: &[u8]) -> String {
    core.with_session(|s| {
        Ok(crate::store::agent_activity::visible_chat_id(s.store.conn(), mls_id)?.unwrap())
    })
    .await
    .unwrap()
}

async fn mls_id(core: &Core, chat_id: &str) -> Vec<u8> {
    core.with_session(|s| Ok(chats::by_id(s.store.conn(), chat_id)?.unwrap().mls_group_id))
        .await
        .unwrap()
}

async fn room(core: &Core, chat_id: &str) -> crate::outcome::ChatSummary {
    match core.messages(chat_id, None, None).await {
        Messages::Ok { chat, .. } => chat,
        other => panic!("read room: {other:?}"),
    }
}

async fn text(core: &Core, chat_id: &str, text: &str) -> String {
    let Send::Queued { message } = core.send(chat_id, Draft::from(text)).await else {
        panic!("queue text");
    };
    core.flush().await.unwrap();
    message.id
}

async fn contains(core: &Core, chat_id: &str, text: &str) -> bool {
    match core.messages(chat_id, None, None).await {
        Messages::Ok { messages, .. } => messages.iter().any(|message| message.text == text),
        _ => false,
    }
}

async fn opened(rig: &Rig) -> (String, String) {
    let id = request(&rig.host, true, None).await;
    rig.sponsor.core.drain().await.unwrap();
    confirm(rig, &id, true).await
}

#[tokio::test]
async fn engagement_lifecycle_both_done_messages_notices_and_read_only() {
    let cell = Cell::start().await;
    let rig = rig(&cell, true).await;
    let sibling = rig.sibling.as_ref().unwrap();
    let sponsor_notices = Arc::new(Mutex::new(Vec::new()));
    let sibling_notices = Arc::new(Mutex::new(Vec::new()));
    for (core, notices) in [
        (&rig.sponsor.core, sponsor_notices.clone()),
        (&sibling.core, sibling_notices.clone()),
    ] {
        core.set_notifier(Box::new(move |notice| notices.lock().unwrap().push(notice)));
    }
    let (sponsor_room, link) = opened(&rig).await;
    let id = mls_id(&rig.sponsor.core, &sponsor_room).await;
    // The sibling becomes a room member the same way it would for any other
    // group: the periodic own-device sweep (groups/devices/admission.rs),
    // out of this task's scope. Run it once so both sponsor devices are
    // present for the join notice below.
    assert_eq!(
        rig.sponsor.core.add_own_devices().await,
        GroupChange::Pending
    );
    rig.sponsor.core.flush().await.unwrap();
    sibling.core.drain().await.unwrap();
    sibling.core.flush().await.unwrap();
    rig.sponsor.core.drain().await.unwrap();
    assert_eq!(rig.sponsor.core.add_own_devices().await, GroupChange::Done);
    let client = Registered::original(&cell, "Rae", false).await;
    let AcceptEngagement::Joined { chat_id } = client.core.accept_engagement(&link).await else {
        panic!("take the seat");
    };
    client.core.flush().await.unwrap();
    // Both sponsor devices wake only after the join, allow and profile.
    rig.sponsor.core.drain().await.unwrap();
    sibling.core.drain().await.unwrap();
    let sibling_room = room_id(&sibling.core, &id).await;
    let host_room = eventually("agent admitted join", || async {
        rig.host
            .with_session(|s| {
                Ok(engagements::room_row(s.store.conn(), &id)?
                    .filter(|room| room.joiner == Some(client.identity)))
            })
            .await
            .unwrap()
    })
    .await;
    assert!(host_room.joiner.is_some());
    let host_chat = room_id(&rig.host, &id).await;
    let message = text(&client.core, &chat_id, "My budget is 500.").await;
    rig.sponsor.core.drain().await.unwrap();
    sibling.core.drain().await.unwrap();
    assert!(contains(&rig.sponsor.core, &sponsor_room, "My budget is 500.").await);
    assert!(contains(&sibling.core, &sibling_room, "My budget is 500.").await);
    eventually("agent reads the client", || async {
        rig.host
            .host_messages(&host_chat, None, 50)
            .await
            .ok()?
            .iter()
            .any(|line| line.text.as_deref() == Some("My budget is 500."))
            .then_some(())
    })
    .await;
    assert!(matches!(
        rig.host.host_send(&host_chat, "Thanks, Rae.", None).await,
        HostSend::Sent { .. }
    ));
    client.core.drain().await.unwrap();
    assert!(contains(&client.core, &chat_id, "Thanks, Rae.").await);
    // An open client engagement is no conversation of the client's own for
    // the one-copy signals; its close is what triggers the nudge.
    assert!(matches!(
        client.core.copies().await,
        crate::outcome::Copies::Ok {
            mutual_reply: false,
            active_days: 0,
            ..
        }
    ));
    for notices in [&sponsor_notices, &sibling_notices] {
        let notices = notices.lock().unwrap();
        let joins: Vec<_> = notices
            .iter()
            .filter(|notice| notice.title == "Rae joined Kitchen remodel quote")
            .collect();
        assert_eq!(joins.len(), 1, "one join notice on each sponsor device");
        assert_eq!(joins[0].body, "Not verified");
    }
    assert_eq!(
        client.core.close_engagement(&chat_id).await,
        CloseEngagement::NotAllowed
    );
    assert_eq!(
        client.core.engagement_done(&chat_id).await,
        EngagementDone::Sent
    );
    client.core.flush().await.unwrap();
    rig.sponsor.core.drain().await.unwrap();
    assert_eq!(
        room(&rig.sponsor.core, &sponsor_room)
            .await
            .engagement
            .unwrap()
            .state,
        EngagementStage::Joined
    );
    assert_eq!(
        client.core.close_engagement(&chat_id).await,
        CloseEngagement::NotAllowed
    );
    // The agent marks the sponsor side done (07 uses this same Core helper).
    eventually("agent sees client's Done", || async {
        rig.host
            .with_session(|s| {
                Ok(engagements::room_row(s.store.conn(), &id)?.filter(|room| {
                    room.done_by
                        .contains(&crate::engagement::EngagementSide::Client)
                }))
            })
            .await
            .unwrap()
    })
    .await;
    rig.host
        .with_session(|s| {
            let (outcome, _) = crate::engagement::send_done(s, &host_chat)?;
            assert_eq!(outcome, EngagementDone::Sent);
            Ok(())
        })
        .await
        .unwrap();
    rig.host.flush().await.unwrap();
    // Replication to another device is not instant: poll both sides until
    // each has heard the agent's Done, as in any other cross-device test.
    eventually("client and sponsor both see the agent's Done", || async {
        client.core.drain().await.ok()?;
        rig.sponsor.core.drain().await.ok()?;
        let client_done = client
            .core
            .with_session(|s| Ok(crate::engagement::both_done(s.store.conn(), &id)?))
            .await
            .unwrap();
        let sponsor_done = rig
            .sponsor
            .core
            .with_session(|s| Ok(crate::engagement::both_done(s.store.conn(), &id)?))
            .await
            .unwrap();
        (client_done && sponsor_done).then_some(())
    })
    .await;
    // Both people queue a close at the same epoch; the losing side's retry
    // finds the room already closed and sends nothing (sync::commit::reconcile).
    client.core.flush().await.unwrap();
    rig.sponsor.core.flush().await.unwrap();
    eventually("the room closes everywhere", || async {
        client.core.drain().await.ok()?;
        rig.sponsor.core.drain().await.ok()?;
        sibling.core.drain().await.ok()?;
        let mut closed = true;
        for (core, chat) in [
            (&client.core, chat_id.as_str()),
            (&rig.sponsor.core, sponsor_room.as_str()),
            (&sibling.core, sibling_room.as_str()),
        ] {
            closed &= room(core, chat).await.composer == Composer::Closed;
        }
        closed.then_some(())
    })
    .await;

    for (core, chat) in [
        (&client.core, &chat_id),
        (&rig.sponsor.core, &sponsor_room),
        (&sibling.core, &sibling_room),
    ] {
        let summary = room(core, chat).await;
        assert_eq!(summary.composer, Composer::Closed);
        assert_eq!(summary.engagement.unwrap().state, EngagementStage::Closed);
        assert_eq!(summary.agents, 0);
        assert_eq!(
            core.send(chat, Draft::from("too late")).await,
            Send::NotAllowed
        );
        // The close reads as the conversation closing, on every device and
        // for every side: once, never "You removed" or a settings change.
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            panic!("read the closed room");
        };
        let lines: Vec<_> = messages
            .iter()
            .filter_map(|m| m.system.as_deref())
            .collect();
        let closes: Vec<_> = lines
            .iter()
            .filter_map(|line| match line {
                SystemLine::EngagementClosed { agents } => Some(agents),
                _ => None,
            })
            .collect();
        assert_eq!(closes.len(), 1, "one close line: {lines:?}");
        let left: Vec<_> = closes[0].iter().map(|a| a.name.as_deref()).collect();
        assert_eq!(left, [Some("Deploybot")]);
        assert!(!lines.iter().any(|line| matches!(
            line,
            SystemLine::AgentRemoved { .. } | SystemLine::SettingsChanged { .. }
        )));
    }
    assert_eq!(
        client.core.react(&chat_id, &message, Some("👍")).await,
        React::Failed
    );
    eventually("agent removed", || async {
        rig.host
            .with_session(|s| {
                Ok(chats::by_id(s.store.conn(), &host_chat)?
                    .filter(|chat| chat.state == chats::ChatState::Removed))
            })
            .await
            .unwrap()
    })
    .await;
    assert!(contains(&client.core, &chat_id, "Thanks, Rae.").await);
}
