//! Private saves and shared pins through a real cell: a save never leaves
//! its device, a pin is an authenticated action every member converges on,
//! and neither outlives or copies its message (ARCHITECTURE.md §1, D10;
//! docs/guidelines/envelopes.md E1–E3; docs/guidelines/app.md F3).

#![allow(clippy::expect_used, clippy::panic)]

#[path = "media_receive/agent.rs"]
mod agent;
#[path = "chat_references/clock.rs"]
mod clock;
#[path = "chat_references/delivery.rs"]
mod delivery;
#[path = "chat_references/lifetime.rs"]
mod lifetime;
#[path = "chat_references/policy.rs"]
mod policy;
mod support;

use std::time::Duration;

use flare_core::Core;
use flare_core::outcome::{
    Event, Message, MessageState, Messages, Reference, ReferenceKind, References, SetPinned,
    SetSaved,
};
use support::devices::link_device;
use support::people::{chat_named, connect, create_account, make_account, only_chat, send};
use support::{Cell, Device, eventually};

const KEEP: &str = "Fixture worth keeping";
const LATER: &str = "Fixture after the pin";
const NEW: &str = "Fixture after the link";
const MISSING: &str = "AAAAAAAAAAAAAAAAAAAAAA";

/// One whole page of `kind`, in one chat or all of them.
async fn refs(core: &Core, chat: Option<&str>, kind: ReferenceKind) -> Vec<Reference> {
    match core.list_references(chat, kind, None).await {
        References::Ok {
            references,
            next_cursor: None,
        } => references,
        other => panic!("could not list {kind:?}: {other:?}"),
    }
}

fn ids(references: &[Reference]) -> Vec<&str> {
    references
        .iter()
        .map(|reference| reference.message_id.as_str())
        .collect()
}

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    match core.messages(chat, None, None).await {
        Messages::Ok { messages, .. } => messages,
        other => panic!("no timeline: {other:?}"),
    }
}

/// Waits for `text` in `chat` in `state`.
async fn arrived(core: &Core, chat: &str, text: &str, state: MessageState) -> Message {
    eventually(&format!("{text:?} is {state:?}"), || async {
        timeline(core, chat)
            .await
            .into_iter()
            .find(|message| message.text == text && message.state == state)
    })
    .await
}

/// Waits until `chat`'s pin shelf holds exactly `expected`.
async fn shelf_is(core: &Core, chat: &str, expected: &[&str]) -> Vec<Reference> {
    eventually(&format!("the pins are {expected:?}"), || async {
        let pins = refs(core, Some(chat), ReferenceKind::Pinned).await;
        (ids(&pins) == expected).then_some(pins)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_stays_on_its_device_and_a_pin_reaches_members_without_a_message() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    send(&ben.core, &ben_chat, KEEP).await;
    let target = arrived(&ana.core, &ana_chat, KEEP, MessageState::Received).await;

    for _ in 0..2 {
        assert_eq!(
            ana.core.set_saved(&ana_chat, &target.id, true).await,
            SetSaved::Ok { saved: true }
        );
    }
    let saved = refs(&ana.core, None, ReferenceKind::Saved).await;
    assert_eq!(ids(&saved), [target.id.as_str()]);
    assert!(saved[0].chat_id == ana_chat && saved[0].message.text == KEEP);
    assert!(saved[0].pinned_by.is_none(), "a save names nobody");
    assert!(
        refs(&ana.core, None, ReferenceKind::Pinned)
            .await
            .is_empty()
    );

    // Repeating the current state sends nothing new.
    let heard = ben.events.lock().expect("Ben's events").len();
    for _ in 0..2 {
        assert_eq!(
            ana.core.set_pinned(&ana_chat, &target.id, true).await,
            SetPinned::Ok { pinned: true }
        );
    }
    let mine = shelf_is(&ana.core, &ana_chat, &[&target.id]).await;
    assert!(mine[0].pinned_by.as_ref().is_some_and(|by| by.mine));
    let theirs = shelf_is(&ben.core, &ben_chat, &[&target.id]).await;
    let by = theirs[0]
        .pinned_by
        .as_ref()
        .expect("Ben sees who pinned it");
    assert!(!by.mine && by.sender.name.as_deref() == Some("Ana"));
    // Ben's shelf changed; his timeline did not receive the message again.
    let events = ben.events.lock().expect("Ben's events")[heard..].to_vec();
    assert!(events.contains(&Event::ReferencesChanged {
        chat_id: ben_chat.clone()
    }));
    assert!(
        !events.iter().any(|event| matches!(event,
            Event::MessagesChanged { messages, .. } if messages.iter().any(|row| row.id == target.id))),
        "a pin replayed its message: {events:?}"
    );
    assert!(theirs[0].message.pinned && mine[0].message.pinned);
    assert_eq!(theirs[0].message.text, KEEP);

    // A later message is a barrier: whatever Ana sent before it has arrived.
    send(&ana.core, &ana_chat, LATER).await;
    arrived(&ben.core, &ben_chat, LATER, MessageState::Received).await;
    assert!(refs(&ben.core, None, ReferenceKind::Saved).await.is_empty());
    let rows = timeline(&ben.core, &ben_chat).await;
    let posts = rows.iter().filter(|row| row.system.is_none()).count();
    assert_eq!(posts, 2, "a pin is not a message: {rows:?}");
    assert_eq!(only_chat(&ben.core).await.expect("Ben's chat").unread, 1);

    // A newly linked device gets no saves and no rebuilt shelf, only what it
    // receives from now on.
    let laptop = link_device(&cell, &ana, "Laptop").await;
    let laptop_chat = eventually("Laptop lists Ben", || chat_named(&laptop.core, "Ben"))
        .await
        .id;
    assert!(
        refs(&laptop.core, None, ReferenceKind::Saved)
            .await
            .is_empty()
    );
    assert!(
        refs(&laptop.core, None, ReferenceKind::Pinned)
            .await
            .is_empty()
    );
    send(&ben.core, &ben_chat, NEW).await;
    let fresh = arrived(&laptop.core, &laptop_chat, NEW, MessageState::Received).await;
    arrived(&ben.core, &ben_chat, NEW, MessageState::Sent).await;
    assert_eq!(
        ben.core.set_pinned(&ben_chat, &fresh.id, true).await,
        SetPinned::Ok { pinned: true }
    );
    let live = shelf_is(&laptop.core, &laptop_chat, &[&fresh.id]).await;
    assert!(live[0].pinned_by.as_ref().is_some_and(|by| !by.mine));
    shelf_is(&ana.core, &ana_chat, &[&fresh.id, &target.id]).await;

    assert_eq!(
        ben.core.set_pinned(&ben_chat, &target.id, false).await,
        SetPinned::Ok { pinned: false }
    );
    shelf_is(&ana.core, &ana_chat, &[&fresh.id]).await;
    assert_eq!(
        ana.core.set_saved(&ana_chat, &target.id, false).await,
        SetSaved::Ok { saved: false }
    );
    assert!(refs(&ana.core, None, ReferenceKind::Saved).await.is_empty());

    assert_eq!(
        ana.core.set_pinned(&ana_chat, MISSING, true).await,
        SetPinned::Unavailable
    );
    assert_eq!(
        ana.core.set_saved(&ana_chat, MISSING, true).await,
        SetSaved::Unavailable
    );
    assert_eq!(
        ana.core.set_pinned("no-such-chat", &target.id, true).await,
        SetPinned::NotFound
    );
    assert_eq!(
        ana.core
            .list_references(Some("no-such-chat"), ReferenceKind::Saved, None)
            .await,
        References::NotFound
    );
    assert_eq!(
        ana.core
            .list_references(None, ReferenceKind::Saved, Some("p.1.AA.AA"))
            .await,
        References::Invalid
    );
    cell.assert_never_logged(&[KEEP, LATER, NEW]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_older_pin_never_revives_a_newer_unpin() {
    let cell = Cell::start().await;
    let ana_install = Device::new(&cell.addr);
    let ana = ana_install.start();
    create_account(&ana.core, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    send(&ben.core, &ben_chat, KEEP).await;
    let target = arrived(&ana.core, &ana_chat, KEEP, MessageState::Received).await;

    // Ana pins while her mailbox loop is stopped: the pin waits in her outbox.
    ana.stop().await;
    let (offline, _) = ana_install.open();
    assert_eq!(
        offline.set_pinned(&ana_chat, &target.id, true).await,
        SetPinned::Ok { pinned: true }
    );
    drop(offline);
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Ben pins and unpins later; his unpin is the newest action.
    for pinned in [true, false] {
        assert_eq!(
            ben.core.set_pinned(&ben_chat, &target.id, pinned).await,
            SetPinned::Ok { pinned }
        );
    }

    // Ana's older pin reaches Ben after his unpin, ahead of her next text.
    let ana = ana_install.start();
    send(&ana.core, &ana_chat, LATER).await;
    arrived(&ben.core, &ben_chat, LATER, MessageState::Received).await;
    assert!(
        refs(&ben.core, Some(&ben_chat), ReferenceKind::Pinned)
            .await
            .is_empty(),
        "an older pin revived a newer unpin"
    );
    shelf_is(&ana.core, &ana_chat, &[]).await;
}
