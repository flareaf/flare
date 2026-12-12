//! Replies, reactions and who made them, forwards and own-device deletion
//! through a real cell (docs/guidelines/delivery.md D2; ARCHITECTURE.md D5,
//! D10).

#![allow(clippy::expect_used, clippy::panic)]

#[path = "message_actions/actors.rs"]
mod actors;
#[path = "media_receive/agent.rs"]
mod agent;
mod support;

use flare_core::outcome::{
    DeleteForMe, Event, Forward, ForwardTargets, Message, MessageState, Messages, React, Reaction,
    ReplyTo, Send,
};
use flare_core::{Core, Draft};
use support::devices::link_device;
use support::people::{chat_named, connect, create_account, has_message, make_account, send};
use support::{Cell, Device, eventually};

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    match core.messages(chat, None, None).await {
        Messages::Ok { messages, .. } => messages,
        other => panic!("could not read {chat}: {other:?}"),
    }
}

async fn received(core: &Core, chat: &str, text: &str) -> Message {
    eventually(&format!("{text:?} is received"), || async {
        timeline(core, chat)
            .await
            .into_iter()
            .find(|message| message.state == MessageState::Received && message.text == text)
    })
    .await
}

async fn reply(core: &Core, chat: &str, target: &Message, text: &str) -> Message {
    let sent = core
        .send(
            chat,
            Draft {
                text: text.to_owned(),
                reply_to: Some(target.id.clone()),
                ..Draft::default()
            },
        )
        .await;
    match sent {
        Send::Queued { message } => message,
        other => panic!("could not reply to {}: {other:?}", target.id),
    }
}

#[tokio::test]
async fn a_reply_names_its_target() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;

    let preview = "é".repeat(140);
    let original = format!("{preview}!");
    send(&ben.core, &ben_chat, &original).await;
    let target = received(&ana.core, &ana_chat, &original).await;
    let answer = "Replying to your message";
    let queued = reply(&ana.core, &ana_chat, &target, answer).await;
    assert_eq!(
        queued.reply_to,
        Some(ReplyTo {
            id: target.id.clone(),
            author: Some("Ben".to_owned()),
            mine: false,
            text: Some(preview.clone()),
            retracted: false,
            text_version: None,
        })
    );
    let delivered = received(&ben.core, &ben_chat, answer).await;
    assert_eq!(
        delivered.reply_to,
        Some(ReplyTo {
            id: target.id,
            author: None,
            mine: true,
            text: Some(preview),
            retracted: false,
            text_version: Some(0),
        })
    );
}

#[tokio::test]
async fn a_new_reaction_replaces_the_old_and_remove_takes_it_back() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;

    send(&ben.core, &ben_chat, "What do you think?").await;
    let target = received(&ana.core, &ana_chat, "What do you think?").await;
    for emoji in [Some("👍"), Some("❤️"), None] {
        let applied = ana.core.react(&ana_chat, &target.id, emoji).await;
        let React::Ok { message } = applied else {
            panic!("could not apply {emoji:?}: {applied:?}");
        };
        let mut expected: Vec<_> = emoji
            .into_iter()
            .map(|emoji| Reaction {
                emoji: emoji.to_owned(),
                count: 1,
                mine: true,
            })
            .collect();
        assert_eq!(message.reactions, expected);
        if let Some(reaction) = expected.first_mut() {
            reaction.mine = false;
        }
        eventually(&format!("Ben sees reactions {expected:?}"), || async {
            timeline(&ben.core, &ben_chat)
                .await
                .iter()
                .any(|message| message.id == target.id && message.reactions == expected)
                .then_some(())
        })
        .await;
    }
}

#[tokio::test]
async fn reacting_to_an_unknown_message_is_not_found() {
    let cell = Cell::start().await;
    let install = Device::new(&cell.addr);
    let ana = install.start();
    create_account(&ana.core, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, _) = connect(&ana, &ben).await;
    eventually("Ana's conversation outbox is empty", || async {
        (!ana.core.sending(&ana_chat).await).then_some(())
    })
    .await;

    // Reopen without draining the outbox; an accidental enqueue stays visible.
    ana.stop().await;
    let (ana, _) = install.open();
    let unknown = flare_core::codec::new_id();
    let outcome = ana.react(&ana_chat, &unknown, Some("👍")).await;
    assert!(matches!(outcome, React::NotFound), "{outcome:?}");
    assert!(!ana.sending(&ana_chat).await, "no reaction is queued");
}

#[tokio::test]
async fn forward_marks_the_copy_and_names_no_source() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    let (source, ben_chat) = connect(&ana, &ben).await;
    let (destination, cy_chat) = connect(&ana, &cy).await;

    let question = "A private question for Ben";
    send(&ana.core, &source, question).await;
    let quoted = received(&ben.core, &ben_chat, question).await;
    let text = "Meet at noon";
    reply(&ben.core, &ben_chat, &quoted, text).await;
    let original = received(&ana.core, &source, text).await;
    assert_eq!(
        original.reply_to.as_ref().map(|reply| reply.id.as_str()),
        Some(quoted.id.as_str())
    );

    let listed = ana.core.forward_targets(&source, &original.id).await;
    let ForwardTargets::Ok { targets } = listed else {
        panic!("could not list forward targets: {listed:?}");
    };
    let [target] = targets.as_slice() else {
        panic!("only Cy should be offered as a forward target: {targets:?}");
    };
    assert_eq!(target.chat.id, destination);
    assert!(target.allowed && target.agents.is_empty());
    let outcome = ana
        .core
        .forward(&source, &original.id, std::slice::from_ref(&destination))
        .await;
    assert!(matches!(outcome, Forward::Sent { count: 1 }), "{outcome:?}");

    let copy = received(&cy.core, &cy_chat, text).await;
    assert!(copy.forwarded);
    assert_ne!(copy.id, original.id);
    assert_eq!(copy.reply_to, None);
    assert_eq!(
        copy.sender
            .as_ref()
            .and_then(|sender| sender.name.as_deref()),
        Some("Ana"),
        "Cy sees the forwarder, not the original author"
    );
}

#[tokio::test]
async fn delete_for_me_reaches_my_other_device() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    let laptop = link_device(&cell, &ana, "Laptop").await;
    let laptop_chat = eventually("Laptop shows the Ben conversation", || {
        chat_named(&laptop.core, "Ben")
    })
    .await
    .id;

    let original = "Keep your copy of this message";
    send(&ana.core, &ana_chat, original).await;
    let delivered = received(&ben.core, &ben_chat, original).await;
    has_message(&laptop.core, &laptop_chat, original, MessageState::Sent).await;
    let ids = vec![delivered.id];
    assert!(
        timeline(&laptop.core, &laptop_chat)
            .await
            .iter()
            .any(|message| ids.contains(&message.id)),
        "Laptop holds the exact envelope before deletion"
    );

    let outcome = ana.core.delete_for_me(&ana_chat, &ids).await;
    assert!(
        matches!(outcome, DeleteForMe::Deleted { count: 1 }),
        "{outcome:?}"
    );
    assert!(
        timeline(&ana.core, &ana_chat)
            .await
            .iter()
            .all(|message| !ids.contains(&message.id)),
        "Ana's device has removed its copy"
    );
    let removed = Event::MessagesRemoved {
        chat_id: laptop_chat.clone(),
        message_ids: ids.clone(),
    };
    eventually("Laptop emits removal for that exact message", || async {
        laptop
            .events
            .lock()
            .expect("Laptop's events")
            .contains(&removed)
            .then_some(())
    })
    .await;
    assert!(
        timeline(&laptop.core, &laptop_chat)
            .await
            .iter()
            .all(|message| !ids.contains(&message.id)),
        "Laptop has removed its own copy"
    );

    // Ben processes a later send from Ana before we check his original.
    let later = "A later message for Ben";
    send(&ana.core, &ana_chat, later).await;
    received(&ben.core, &ben_chat, later).await;
    assert!(
        timeline(&ben.core, &ben_chat)
            .await
            .iter()
            .any(|message| ids.contains(&message.id) && message.text == original),
        "Ben still reads the original after Ana deletes her copies"
    );
}
