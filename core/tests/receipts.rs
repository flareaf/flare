//! Read receipts and synced privacy through a real cell (Q7, Q13;
//! ARCHITECTURE.md D5, D10; docs/guidelines/envelopes.md E2).

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{
    AgentPolicy, ChatKind, ChatSummary, Contacts, CreateGroup, Event, GroupInfoResult, MarkRead,
    Message, MessageState, Messages, Privacy, SetPrivacy,
};
use support::devices::link_device;
use support::people::{chat_named, connect, has_message, make_account, send};
use support::{Cell, Running, eventually};

struct Direct {
    ana: Running,
    ben: Running,
    ana_chat: String,
    ben_chat: String,
    cell: Cell,
}

impl Direct {
    async fn start() -> Self {
        let cell = Cell::start().await;
        let ana = make_account(&cell, "Ana").await;
        let ben = make_account(&cell, "Ben").await;
        let (ana_chat, ben_chat) = connect(&ana, &ben).await;
        Self {
            ana,
            ben,
            ana_chat,
            ben_chat,
            cell,
        }
    }
}

async fn set(core: &Core, key: &str, value: &str) {
    assert_eq!(core.set_privacy(key, value).await, SetPrivacy::Ok);
}

async fn mark(core: &Core, chat: &str) {
    assert_eq!(core.mark_read(chat).await, MarkRead::Ok);
}

async fn page(core: &Core, chat: &str) -> (ChatSummary, Vec<Message>) {
    match core.messages(chat, None, None).await {
        Messages::Ok { chat, messages, .. } => (chat, messages),
        other => panic!("no timeline for {chat}: {other:?}"),
    }
}

async fn message(core: &Core, chat: &str, text: &str) -> Message {
    page(core, chat)
        .await
        .1
        .into_iter()
        .find(|row| row.text == text)
        .expect("the message was already delivered")
}

async fn assert_sent(core: &Core, chat: &str, text: &str) {
    let row = message(core, chat, text).await;
    assert_eq!((row.state, row.read_at), (MessageState::Sent, None));
}

async fn wait_for_read(core: &Core, chat: &str, text: &str) -> u64 {
    has_message(core, chat, text, MessageState::Read).await;
    let row = message(core, chat, text).await;
    let read_at = row.read_at.expect("a read message has a receipt time");
    assert!(read_at >= row.at);
    read_at
}

/// The following message shares the same sender and chat outbox as any
/// receipt, so delivery fences the preceding mark without a sleep.
async fn fence(sender: &Core, from: &str, reader: &Core, to: &str, text: &str) {
    send(sender, from, text).await;
    has_message(sender, from, text, MessageState::Sent).await;
    has_message(reader, to, text, MessageState::Received).await;
}

async fn reachable(core: &Core, name: &str) -> String {
    eventually(&format!("{name} has reach"), || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.reachable && row.name.as_deref() == Some(name))
            .map(|row| row.id)
    })
    .await
}

async fn create_group(core: &Core, name: &str, ids: &[String]) -> String {
    let outcome = core.create_group(name, ids, false).await;
    let CreateGroup::Started { chat_id } = outcome else {
        panic!("could not create {name}: {outcome:?}");
    };
    chat_id
}

async fn joined(core: &Core, name: &str, people: u32) -> String {
    eventually(&format!("{name} has {people} people"), || async {
        chat_named(core, name)
            .await
            .filter(|row| row.kind == ChatKind::Group && row.people == people)
    })
    .await
    .id
}

async fn group_policy(core: &Core, chat: &str) -> AgentPolicy {
    match core.group_info(chat).await {
        GroupInfoResult::Ok { info } => info.agent_policy,
        other => panic!("group settings are not available: {other:?}"),
    }
}

#[tokio::test]
async fn reading_sends_a_receipt_and_my_message_shows_read() {
    let d = Direct::start().await;
    let (ana, ben) = (&d.ana.core, &d.ben.core);
    let text = "The first receipt";
    fence(ana, &d.ana_chat, ben, &d.ben_chat, text).await;
    assert_sent(ana, &d.ana_chat, text).await;

    assert_eq!(page(ben, &d.ben_chat).await.0.unread, 1);
    mark(ben, &d.ben_chat).await;
    assert_eq!(page(ben, &d.ben_chat).await.0.unread, 0);
    wait_for_read(ana, &d.ana_chat, text).await;
}

#[tokio::test]
async fn with_receipts_off_none_is_sent_and_none_is_shown() {
    let d = Direct::start().await;
    let (ana, ben) = (&d.ana.core, &d.ben.core);
    let first = "Read while Ben is private";
    let second = "Read while Ana is private";

    set(ben, "read_receipts", "off").await;
    fence(ana, &d.ana_chat, ben, &d.ben_chat, first).await;
    mark(ben, &d.ben_chat).await;
    fence(ben, &d.ben_chat, ana, &d.ana_chat, "Ben confirms").await;
    assert_sent(ana, &d.ana_chat, first).await;

    set(ben, "read_receipts", "on").await;
    set(ana, "read_receipts", "off").await;
    fence(ana, &d.ana_chat, ben, &d.ben_chat, second).await;
    mark(ben, &d.ben_chat).await;
    fence(ben, &d.ben_chat, ana, &d.ana_chat, "Ben confirms again").await;
    assert_sent(ana, &d.ana_chat, second).await;

    set(ana, "read_receipts", "on").await;
    let read_at = wait_for_read(ana, &d.ana_chat, second).await;
    assert_eq!(wait_for_read(ana, &d.ana_chat, first).await, read_at);
    set(ana, "read_receipts", "off").await;
    assert_sent(ana, &d.ana_chat, second).await;
    set(ana, "read_receipts", "on").await;
    assert_eq!(wait_for_read(ana, &d.ana_chat, second).await, read_at);
}

#[tokio::test]
async fn a_group_message_is_read_when_every_person_has_read_it() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    connect(&ana, &ben).await;
    connect(&ana, &cy).await;
    let (ana, ben, cy) = (&ana.core, &ben.core, &cy.core);
    let ids = [reachable(ana, "Ben").await, reachable(ana, "Cy").await];
    let group = "Receipt crew";
    let ana_chat = create_group(ana, group, &ids).await;
    let ben_chat = joined(ben, group, 3).await;
    let cy_chat = joined(cy, group, 3).await;

    let text = "Hello crew";
    fence(ana, &ana_chat, ben, &ben_chat, text).await;
    has_message(cy, &cy_chat, text, MessageState::Received).await;
    mark(ben, &ben_chat).await;
    let reply = "Ben has read it";
    fence(ben, &ben_chat, ana, &ana_chat, reply).await;
    assert_sent(ana, &ana_chat, text).await;

    has_message(cy, &cy_chat, reply, MessageState::Received).await;
    mark(cy, &cy_chat).await;
    wait_for_read(ana, &ana_chat, text).await;
}

#[tokio::test]
async fn my_read_position_syncs_to_my_other_device_with_receipts_off() {
    let d = Direct::start().await;
    let (ana, ben) = (&d.ana.core, &d.ben.core);
    let laptop = link_device(&d.cell, &d.ana, "Laptop").await;
    let laptop_chat = eventually("Laptop lists Ben's chat", || {
        chat_named(&laptop.core, "Ben")
    })
    .await
    .id;
    set(ana, "read_receipts", "off").await;
    eventually("the linked device also has receipts off", || async {
        matches!(
            laptop.core.privacy().await,
            Privacy::Ok {
                read_receipts: false,
                ..
            }
        )
        .then_some(())
    })
    .await;

    let text = "Unread on two devices";
    fence(ben, &d.ben_chat, ana, &d.ana_chat, text).await;
    has_message(&laptop.core, &laptop_chat, text, MessageState::Received).await;
    assert_eq!(page(ana, &d.ana_chat).await.0.unread, 1);
    assert_eq!(page(&laptop.core, &laptop_chat).await.0.unread, 1);

    mark(ana, &d.ana_chat).await;
    eventually("the linked device learns this read position", || async {
        (page(&laptop.core, &laptop_chat).await.0.unread == 0).then_some(())
    })
    .await;
    fence(ana, &d.ana_chat, ben, &d.ben_chat, "No public receipt").await;
    assert_sent(ben, &d.ben_chat, text).await;

    let next = "After the read position";
    fence(ben, &d.ben_chat, ana, &d.ana_chat, next).await;
    has_message(&laptop.core, &laptop_chat, next, MessageState::Received).await;
    assert_eq!(page(ana, &d.ana_chat).await.0.unread, 1);
    assert_eq!(page(&laptop.core, &laptop_chat).await.0.unread, 1);
}

#[tokio::test]
async fn the_receipts_switch_syncs_to_my_other_device() {
    let cell = Cell::start().await;
    let phone = make_account(&cell, "Ana").await;
    let laptop = link_device(&cell, &phone, "Laptop").await;
    assert_eq!(
        laptop.core.privacy().await,
        Privacy::Ok {
            read_receipts: true,
            disappearing: None,
            new_group_agents: AgentPolicy::AskFirst,
        }
    );

    set(&phone.core, "read_receipts", "off").await;
    set(&phone.core, "new_chat_timer", "604800").await;
    set(&phone.core, "new_group_agents", "allow").await;
    let expected = Privacy::Ok {
        read_receipts: false,
        disappearing: Some(604_800),
        new_group_agents: AgentPolicy::Allow,
    };
    eventually(
        "all privacy preferences reach the linked device",
        || async { (laptop.core.privacy().await == expected).then_some(()) },
    )
    .await;
    eventually("the linked device invalidates its privacy view", || async {
        laptop
            .events
            .lock()
            .expect("event listener is live")
            .iter()
            .any(|event| matches!(event, Event::PrivacyChanged))
            .then_some(())
    })
    .await;
    assert_eq!(phone.core.privacy().await, expected);

    set(&laptop.core, "read_receipts", "on").await;
    eventually("the switch also syncs in the other direction", || async {
        matches!(
            phone.core.privacy().await,
            Privacy::Ok {
                read_receipts: true,
                ..
            }
        )
        .then_some(())
    })
    .await;
}

#[tokio::test]
async fn an_invalid_privacy_value_is_refused() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    set(&ana.core, "new_chat_timer", "86400").await;
    for (key, value) in [
        ("new_chat_timer", "7"),
        ("read_receipts", "true"),
        ("new_group_agents", "ask"),
        ("unknown", "on"),
    ] {
        assert_eq!(ana.core.set_privacy(key, value).await, SetPrivacy::Invalid);
    }
    assert_eq!(
        ana.core.privacy().await,
        Privacy::Ok {
            read_receipts: true,
            disappearing: Some(86_400),
            new_group_agents: AgentPolicy::AskFirst,
        }
    );
}

#[tokio::test]
async fn a_new_group_takes_my_agents_default() {
    let d = Direct::start().await;
    let (ana, ben) = (&d.ana.core, &d.ben.core);
    let ids = [reachable(ana, "Ben").await];
    let mut prior = Vec::new();
    for (name, setting, policy) in [
        ("Unchanged default", None, AgentPolicy::AskFirst),
        ("Agents allowed", Some("allow"), AgentPolicy::Allow),
        ("Agents forbidden", Some("forbid"), AgentPolicy::Forbid),
        ("Ask first again", Some("ask_first"), AgentPolicy::AskFirst),
    ] {
        if let Some(setting) = setting {
            set(ana, "new_group_agents", setting).await;
        }
        let ana_chat = create_group(ana, name, &ids).await;
        let ben_chat = joined(ben, name, 2).await;
        assert_eq!(group_policy(ben, &ben_chat).await, policy);
        prior.push((ana_chat, policy));
    }
    for (chat, policy) in prior {
        assert_eq!(group_policy(ana, &chat).await, policy);
    }
}

#[tokio::test]
async fn observed_a_does_not_mark_later_b() {
    let d = Direct::start().await;
    let (ana, ben, chat) = (&d.ana.core, &d.ben.core, &d.ana_chat);
    let laptop = link_device(&d.cell, &d.ana, "Laptop").await;
    let laptop_chat = eventually("Laptop lists Ben's chat", || {
        chat_named(&laptop.core, "Ben")
    })
    .await
    .id;
    let (on_laptop, in_chat) = (&laptop.core, laptop_chat.as_str());
    let laptop_unread = move |count: u32| async move {
        (page(on_laptop, in_chat).await.0.unread == count).then_some(())
    };
    fence(ben, &d.ben_chat, ana, chat, "Seen A").await;
    fence(ben, &d.ben_chat, ana, chat, "Not yet B").await;
    has_message(
        &laptop.core,
        &laptop_chat,
        "Not yet B",
        MessageState::Received,
    )
    .await;
    let a = message(ana, chat, "Seen A").await;
    assert_eq!(ana.mark_seen(chat, &a.id, &a.cursor).await, MarkRead::Ok);
    assert_eq!(page(ana, chat).await.0.unread, 1);
    wait_for_read(ben, &d.ben_chat, "Seen A").await;
    eventually("the laptop reads through A only", || laptop_unread(1)).await;
    // Seeing A again queues neither a receipt nor anything else.
    assert_eq!(ana.mark_seen(chat, &a.id, &a.cursor).await, MarkRead::Ok);
    assert!(!ana.sending(chat).await);
    fence(ana, chat, ben, &d.ben_chat, "Ana fences").await;
    assert_sent(ben, &d.ben_chat, "Not yet B").await;

    // With receipts off, seeing B moves only my own position to B.
    set(ana, "read_receipts", "off").await;
    fence(ben, &d.ben_chat, ana, chat, "After B").await;
    has_message(
        &laptop.core,
        &laptop_chat,
        "After B",
        MessageState::Received,
    )
    .await;
    let b = message(ana, chat, "Not yet B").await;
    assert_eq!(ana.mark_seen(chat, &b.id, &b.cursor).await, MarkRead::Ok);
    assert_eq!(page(ana, chat).await.0.unread, 1);
    eventually("the laptop reads through B only", || laptop_unread(1)).await;
    fence(ana, chat, ben, &d.ben_chat, "Ana fences again").await;
    assert_sent(ben, &d.ben_chat, "Not yet B").await;
}
