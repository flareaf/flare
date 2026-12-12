//! Disappearing messages expire on each install, including linked and closed
//! devices (ARCHITECTURE.md D10, §8; docs/guidelines/envelopes.md E2, E4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{Event, Message, Messages, Send, SetPrivacy, SetTimer, SystemLine};
use support::devices::link_device;
use support::people::{chat_named, connect, create_account, make_account};
use support::{Cell, Device, Running, eventually};

const SHORT: u32 = 2;

async fn timeline(core: &Core, chat_id: &str) -> Vec<Message> {
    match core.messages(chat_id, None, None).await {
        Messages::Ok { messages, .. } => messages,
        other => panic!("cannot read {chat_id}'s timeline: {other:?}"),
    }
}

async fn set_timer(core: &Core, chat_id: &str, seconds: Option<u32>) {
    match core.set_timer(chat_id, seconds).await {
        SetTimer::Ok { chat } => assert_eq!(chat.timer, seconds),
        other => panic!("cannot set timer in {chat_id}: {other:?}"),
    }
}

async fn timer_line(core: &Core, chat_id: &str, seconds: Option<u32>) -> Message {
    eventually("the chat and its system line show the timer change", || async {
        let Messages::Ok { chat, messages, .. } = core.messages(chat_id, None, None).await else {
            return None;
        };
        if chat.timer != seconds {
            return None;
        }
        messages.into_iter().find(|message| {
            matches!(message.system.as_deref(), Some(SystemLine::TimerSet { seconds: seen, .. }) if *seen == seconds)
        })
    })
    .await
}

async fn send(core: &Core, chat_id: &str, text: &str) -> Message {
    match core.send(chat_id, text.into()).await {
        Send::Queued { message } => message,
        other => panic!("could not send {text:?}: {other:?}"),
    }
}

async fn delivered(device: &Running, chat_id: &str, id: &str) -> Message {
    // The event holds the stored message even if its short timer has already
    // fired by the time the test checks; absence alone never proves delivery.
    eventually("the device receives the specific sent message", || async {
        let events = device.events.lock().expect("device events");
        events.iter().find_map(|event| match event {
            Event::MessagesChanged {
                chat_id: chat,
                messages,
            } if chat == chat_id => messages.iter().find(|message| message.id == id).cloned(),
            _ => None,
        })
    })
    .await
}

async fn removed(device: &Running, chat_id: &str, id: &str) {
    eventually(
        "the device reports expiry of the specific message",
        || async {
            device
                .events
                .lock()
                .expect("device events")
                .iter()
                .any(|event| {
                    matches!(event, Event::MessagesRemoved { chat_id: chat, message_ids }
                    if chat == chat_id && message_ids.iter().any(|message_id| message_id == id))
                })
                .then_some(())
        },
    )
    .await;
    assert!(
        timeline(&device.core, chat_id)
            .await
            .iter()
            .all(|message| message.id != id)
    );
}

fn assert_expiry(message: &Message, seconds: u32) {
    let deadline = message.at + u64::from(seconds) * 1_000;
    assert_eq!(message.expires_at, Some(deadline));
}

#[tokio::test]
async fn a_timer_reaches_the_other_side_with_a_system_line() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;

    set_timer(&ana.core, &ana_chat, Some(604_800)).await;
    let mine = timer_line(&ana.core, &ana_chat, Some(604_800)).await;
    assert!(matches!(
        mine.system.as_deref(),
        Some(SystemLine::TimerSet { by: None, .. })
    ));
    assert_eq!(mine.expires_at, None);

    let theirs = timer_line(&ben.core, &ben_chat, Some(604_800)).await;
    assert!(matches!(
        theirs.system.as_deref(),
        Some(SystemLine::TimerSet { by: Some(sender), .. })
            if sender.name.as_deref() == Some("Ana")
    ));
    assert_eq!(theirs.expires_at, None);
}

#[tokio::test]
async fn a_message_disappears_on_every_device() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    let laptop = link_device(&cell, &ana, "Laptop").await;
    let laptop_chat = eventually("Laptop has the Ben chat", || {
        chat_named(&laptop.core, "Ben")
    })
    .await
    .id;

    set_timer(&ana.core, &ana_chat, Some(SHORT)).await;
    tokio::join!(
        timer_line(&ben.core, &ben_chat, Some(SHORT)),
        timer_line(&laptop.core, &laptop_chat, Some(SHORT)),
    );
    let sent = send(&ana.core, &ana_chat, "This goes on every device").await;
    let (peer, sibling) = tokio::join!(
        delivered(&ben, &ben_chat, &sent.id),
        delivered(&laptop, &laptop_chat, &sent.id),
    );
    for message in [&sent, &peer, &sibling] {
        assert_expiry(message, SHORT);
        assert_eq!(message.text, sent.text);
    }
    tokio::join!(
        removed(&ana, &ana_chat, &sent.id),
        removed(&ben, &ben_chat, &sent.id),
        removed(&laptop, &laptop_chat, &sent.id),
    );
}

#[tokio::test]
async fn a_message_due_while_closed_is_gone_on_open() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let install = Device::new(&cell.addr);
    let ben = install.start();
    create_account(&ben.core, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;

    set_timer(&ana.core, &ana_chat, Some(SHORT)).await;
    timer_line(&ben.core, &ben_chat, Some(SHORT)).await;
    let sent = send(&ana.core, &ana_chat, "Expires while Ben is away").await;
    let peer = delivered(&ben, &ben_chat, &sent.id).await;
    assert_expiry(&peer, SHORT);
    assert_eq!(peer.expires_at, sent.expires_at);
    assert!(
        timeline(&ben.core, &ben_chat)
            .await
            .iter()
            .any(|message| message.id == sent.id)
    );
    ben.stop().await;

    // Ana's removal proves the shared deadline passed while Ben was closed.
    removed(&ana, &ana_chat, &sent.id).await;
    let (reopened, _) = install.open();
    assert!(
        timeline(&reopened, &ben_chat)
            .await
            .iter()
            .all(|message| message.id != sent.id)
    );
}

#[tokio::test]
async fn turning_the_timer_off_stops_new_expiry() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;

    let before = send(&ana.core, &ana_chat, "Before any timer").await;
    assert_eq!(
        delivered(&ben, &ben_chat, &before.id).await.expires_at,
        None
    );
    set_timer(&ana.core, &ana_chat, Some(SHORT)).await;
    timer_line(&ben.core, &ben_chat, Some(SHORT)).await;
    let stamped = send(&ana.core, &ana_chat, "While the timer is on").await;
    let peer = delivered(&ben, &ben_chat, &stamped.id).await;
    assert_expiry(&stamped, SHORT);
    assert_expiry(&peer, SHORT);

    set_timer(&ana.core, &ana_chat, None).await;
    assert_eq!(
        timer_line(&ben.core, &ben_chat, None).await.expires_at,
        None
    );
    let after = send(&ana.core, &ana_chat, "After the timer is off").await;
    assert_eq!(after.expires_at, None);
    assert_eq!(delivered(&ben, &ben_chat, &after.id).await.expires_at, None);

    // Disabling is not retrospective: the stamped message still expires,
    // and the messages outside that interval are still unstamped afterward.
    tokio::join!(
        removed(&ana, &ana_chat, &stamped.id),
        removed(&ben, &ben_chat, &stamped.id),
    );
    for (core, chat_id) in [(&ana.core, &ana_chat), (&ben.core, &ben_chat)] {
        let messages = timeline(core, chat_id).await;
        for id in [&before.id, &after.id] {
            assert_eq!(
                messages
                    .iter()
                    .find(|message| &message.id == id)
                    .expect("unstamped message remains")
                    .expires_at,
                None,
            );
        }
    }
}

#[tokio::test]
async fn an_invalid_timer_is_refused() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, _) = connect(&ana, &ben).await;

    for seconds in [0, 31_536_001] {
        assert!(matches!(
            ana.core.set_timer(&ana_chat, Some(seconds)).await,
            SetTimer::Invalid
        ));
    }
    let Messages::Ok { chat, messages, .. } = ana.core.messages(&ana_chat, None, None).await else {
        panic!("Ana's chat is open");
    };
    assert_eq!(chat.timer, None);
    assert!(
        messages
            .iter()
            .all(|message| !matches!(message.system.as_deref(), Some(SystemLine::TimerSet { .. })))
    );
}

#[tokio::test]
async fn the_privacy_default_starts_automatically_in_a_new_direct_chat() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    assert_eq!(
        ana.core.set_privacy("new_chat_timer", "86400").await,
        SetPrivacy::Ok
    );
    assert!(matches!(
        ana.core.privacy().await,
        flare_core::outcome::Privacy::Ok {
            disappearing: Some(86_400),
            ..
        }
    ));
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;

    // No set_timer call: the first send is already covered by the default,
    // and Ben receives the timer through the ordinary MLS stream.
    let sent = send(&ana.core, &ana_chat, "The first message gets the default").await;
    assert_expiry(&sent, 86_400);
    let peer = delivered(&ben, &ben_chat, &sent.id).await;
    assert_expiry(&peer, 86_400);
    timer_line(&ana.core, &ana_chat, Some(86_400)).await;
    timer_line(&ben.core, &ben_chat, Some(86_400)).await;
}
