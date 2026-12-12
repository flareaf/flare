//! Who reacted, resolved only when someone asks, under the labels this chat
//! knows them by (ARCHITECTURE.md D10, §6; docs/guidelines/app.md F2, F3;
//! agents.md A5).

use std::collections::HashSet;
use std::time::Duration;

use flare_core::agents::host::HostSend;
use flare_core::codec::new_id;
use flare_core::outcome::{
    AgentChatSetting, AgentConsentOutcome, ChatKind, Chats, Composer, Contacts, CreateGroup,
    GroupInfoResult, Message, MessageState, React, ReactionActor, ReactionActors, Retract, Roles,
    Send, SetAgentSetting, SetPrivacy, SetTimer,
};
use flare_core::{Core, Draft};

use super::agent::{self, LABEL};
use super::received;
use crate::support::people::{chat_named, connect, has_message, make_account};
use crate::support::{Cell, eventually};

const ROOM: &str = "Launch review";

async fn actors(core: &Core, chat: &str, id: &str, emoji: &str) -> Vec<ReactionActor> {
    match core.reaction_actors(chat, id, emoji, None).await {
        ReactionActors::Ok {
            actors,
            next_cursor: None,
        } => actors,
        other => panic!("could not list {emoji} on {id}: {other:?}"),
    }
}

async fn react(core: &Core, chat: &str, id: &str, emoji: Option<&str>) {
    let outcome = core.react(chat, id, emoji).await;
    assert!(matches!(outcome, React::Ok { .. }), "{outcome:?}");
}

async fn queued(core: &Core, chat: &str, text: &str) -> Message {
    match core.send(chat, Draft::from(text)).await {
        Send::Queued { message } => message,
        other => panic!("could not send {text:?}: {other:?}"),
    }
}

#[tokio::test]
async fn reactors_are_named_once_each_with_agent_furniture_and_leave_when_removed() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    connect(&ana, &ben).await;
    let ben_id = eventually("Ana can add Ben to groups", || async {
        let Contacts::Ok { contacts } = ana.core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.reachable && contact.name.as_deref() == Some("Ben"))
            .map(|contact| contact.id)
    })
    .await;
    assert_eq!(
        ana.core.set_privacy("new_group_agents", "allow").await,
        SetPrivacy::Ok
    );
    let CreateGroup::Started { chat_id: room } =
        ana.core.create_group(ROOM, &[ben_id], false).await
    else {
        panic!("could not create {ROOM}");
    };
    let ben_room = eventually("both devices have installed the room", || async {
        let chat = chat_named(&ben.core, ROOM).await?;
        matches!(ana.core.group_info(&room).await, GroupInfoResult::Ok { .. }).then_some(chat.id)
    })
    .await;
    let roles = Roles {
        read: true,
        react: true,
        ..Roles::default()
    };
    let (host, _install, agent_id) = agent::admit(&cell.addr, &ana.core, &room, roles).await;
    let direct = AgentChatSetting {
        send_without_asking: true,
        without_asking_until: None,
        mentions_only: false,
    };
    assert_eq!(
        ana.core.set_agent_setting(&agent_id, &room, direct).await,
        SetAgentSetting::Sent
    );
    // Ben's own traffic waits until he allows the agent he did not add.
    let waiting = eventually("Ben is asked about the agent", || async {
        match chat_named(&ben.core, ROOM).await?.composer {
            Composer::NeedsConsent { agents } => agents.into_iter().next(),
            _ => None,
        }
    })
    .await;
    assert_eq!(
        ben.core.agent_consent(&ben_room, &waiting, true).await,
        AgentConsentOutcome::Sent
    );

    let target = queued(&ana.core, &room, "Ship it?").await;
    received(&ben.core, &ben_room, "Ship it?").await;
    react(&ana.core, &room, &target.id, Some("👍")).await;
    react(&ben.core, &ben_room, &target.id, Some("👍")).await;
    let host_room = eventually("the agent lists the room", || async {
        let Chats::Ok { chats } = host.core.chats().await else {
            return None;
        };
        chats
            .into_iter()
            .find(|chat| chat.kind == ChatKind::Group)
            .map(|chat| chat.id)
    })
    .await;
    eventually("the agent reacts once it may", || async {
        matches!(
            host.core.host_react(&host_room, &target.id, "👍").await,
            HostSend::Sent { .. }
        )
        .then_some(())
    })
    .await;

    let listed = eventually("Ana resolves all three reactors", || async {
        let listed = actors(&ana.core, &room, &target.id, "👍").await;
        (listed.len() == 3).then_some(listed)
    })
    .await;
    let ids: HashSet<_> = listed
        .iter()
        .map(|actor| actor.sender.id.as_str())
        .collect();
    assert_eq!(ids.len(), 3, "no reactor is listed twice: {listed:?}");
    let [me] = listed.iter().filter(|actor| actor.mine).collect::<Vec<_>>()[..] else {
        panic!("exactly one reactor is me: {listed:?}");
    };
    assert!(me.sender.agent.is_none());
    let person = listed
        .iter()
        .find(|actor| actor.sender.name.as_deref() == Some("Ben"))
        .expect("Ben is named");
    assert!(!person.mine && person.sender.agent.is_none());
    let software = listed
        .iter()
        .find_map(|actor| actor.sender.agent.as_deref().map(|badge| (actor, badge)))
        .expect("the agent carries its badge");
    assert_eq!(software.0.sender.name.as_deref(), Some(LABEL));
    assert_eq!(software.1.label, LABEL);
    assert!(software.1.sponsor_is_me && !software.0.mine);
    assert!(actors(&ana.core, &room, &target.id, "❤️").await.is_empty());

    react(&ben.core, &ben_room, &target.id, None).await;
    eventually("Ana's list drops the reaction Ben took back", || async {
        let listed = actors(&ana.core, &room, &target.id, "👍").await;
        (listed.len() == 2
            && listed
                .iter()
                .all(|actor| actor.sender.name.as_deref() != Some("Ben")))
        .then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_gone_target_has_no_reactors_to_show() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;

    let kept = queued(&ana.core, &ana_chat, "Kept").await;
    received(&ben.core, &ben_chat, "Kept").await;
    react(&ben.core, &ben_chat, &kept.id, Some("👍")).await;
    let listed = eventually("Ana sees Ben's reaction", || async {
        let listed = actors(&ana.core, &ana_chat, &kept.id, "👍").await;
        (!listed.is_empty()).then_some(listed)
    })
    .await;
    assert_eq!(listed[0].sender.name.as_deref(), Some("Ben"));
    assert!(!listed[0].mine);
    let (chat, kept_id, unknown) = (ana_chat.as_str(), kept.id.as_str(), new_id());
    for (chat, id, emoji, cursor, expected) in [
        (chat, kept_id, "ok", None, ReactionActors::Invalid),
        (
            chat,
            kept_id,
            "👍",
            Some("1.short"),
            ReactionActors::Invalid,
        ),
        (
            chat,
            unknown.as_str(),
            "👍",
            None,
            ReactionActors::Unavailable,
        ),
        (
            "no-such-chat",
            kept_id,
            "👍",
            None,
            ReactionActors::NotFound,
        ),
    ] {
        assert_eq!(
            ana.core.reaction_actors(chat, id, emoji, cursor).await,
            expected
        );
    }

    let taken = queued(&ana.core, &ana_chat, "Take this back").await;
    has_message(&ana.core, &ana_chat, "Take this back", MessageState::Sent).await;
    react(&ana.core, &ana_chat, &taken.id, Some("😮")).await;
    assert_eq!(actors(&ana.core, &ana_chat, &taken.id, "😮").await.len(), 1);
    assert!(matches!(
        ana.core
            .retract(&ana_chat, std::slice::from_ref(&taken.id))
            .await,
        Retract::Ok { .. }
    ));
    assert_eq!(
        ana.core
            .reaction_actors(&ana_chat, &taken.id, "😮", None)
            .await,
        ReactionActors::Unavailable
    );

    assert!(matches!(
        ana.core.set_timer(&ana_chat, Some(2)).await,
        SetTimer::Ok { .. }
    ));
    let brief = queued(&ana.core, &ana_chat, "Gone soon").await;
    let deadline = brief.expires_at.expect("the timer applies");
    react(&ana.core, &ana_chat, &brief.id, Some("🔥")).await;
    let [mine] = &actors(&ana.core, &ana_chat, &brief.id, "🔥").await[..] else {
        panic!("only my reaction is listed");
    };
    assert!(mine.mine);
    let wait = deadline.saturating_sub(brief.at) + 100;
    tokio::time::sleep(Duration::from_millis(wait)).await;
    assert_eq!(
        ana.core
            .reaction_actors(&ana_chat, &brief.id, "🔥", None)
            .await,
        ReactionActors::Unavailable
    );
}
