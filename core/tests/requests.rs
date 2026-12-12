//! Requests by handle against a real cell (ARCHITECTURE.md D4; docs/guidelines/delivery.md D10).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "requests/evidence.rs"]
mod evidence;
mod support;

use std::time::Duration;

use evidence::{contact_id, observe_welcome};
use flare_core::Core;
use flare_core::outcome::{
    AskHandle, BlockedList, Chats, ContactResult, Devices, Event, MessageState, RequestAction,
    RequestSummary, Requests, TakeHandle,
};
use rusqlite::{Connection, OpenFlags, params};
use support::devices::link_install;
use support::people::{create_account, has_message, make_account, send};
use support::{Cell, Device, Running, eventually};
use tokio::time::{Instant, sleep_until};

const SETTLE: Duration = Duration::from_secs(10);

struct People {
    cell: Cell,
    ana: Running,
    ben: Running,
    ana_install: Device,
    ben_install: Device,
    bindings_settle: Instant,
}

impl People {
    async fn start() -> Self {
        let cell = Cell::start_with(&[
            ("FLARE_SERVER", ""),
            ("FLARE_DIRECTORY", ""),
            ("FLARE_PEERS", ""),
            ("FLARE_VRF_KEY", ""),
            ("FLARE_METRICS_DIR", ""),
            ("FLARE_APNS_KEY", ""),
            ("FLARE_APNS_KEY_ID", ""),
            ("FLARE_APNS_TEAM_ID", ""),
            ("FLARE_APNS_TOPIC", ""),
            ("FLARE_FCM_SERVICE_ACCOUNT", ""),
            ("FLARE_TURN_KEY_ID", ""),
            ("FLARE_TURN_API_TOKEN", ""),
        ])
        .await;
        let genesis_settles = Instant::now() + SETTLE;
        let ana_install = Device::new(&cell.addr);
        let ben_install = Device::new(&cell.addr);
        let (ana, ben) = (ana_install.start(), ben_install.start());
        create_account(&ana.core, "Ana").await;
        create_account(&ben.core, "Ben").await;
        sleep_until(genesis_settles).await;
        for (device, handle) in [(&ana, "ana"), (&ben, "ben")] {
            assert!(matches!(
                device.core.take_handle(handle).await,
                TakeHandle::Taken { handle: taken } if taken == handle
            ));
        }
        // Both writes precede this deadline; QR enrollment can overlap the wait.
        let bindings_settle = Instant::now() + SETTLE;
        Self {
            cell,
            ana,
            ben,
            ana_install,
            ben_install,
            bindings_settle,
        }
    }

    async fn ask_ben(&self) -> String {
        sleep_until(self.bindings_settle).await;
        assert_eq!(self.ana.core.ask_handle("ben").await, AskHandle::Sent);
        incoming(&self.ben).await
    }

    async fn link_laptop(&self, original: &Running) -> (Device, Running) {
        let install = Device::new(&self.cell.addr);
        link_install(&install, original, "Laptop").await;
        let laptop = install.start();
        (install, laptop)
    }
}

fn changes(device: &Running) -> usize {
    device
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| **event == Event::RequestsChanged)
        .count()
}

async fn requests(core: &Core) -> Vec<RequestSummary> {
    match core.requests().await {
        Requests::Ok { requests } => requests,
        other => panic!("read requests: {other:?}"),
    }
}

async fn incoming(device: &Running) -> String {
    eventually("Ana's request is visible and announced", || async {
        let mut list = requests(&device.core).await;
        if list.is_empty() || changes(device) == 0 {
            return None;
        }
        assert_eq!(list.len(), 1);
        let request = list.pop().unwrap();
        assert_eq!(request.handle, "ana");
        Some(request.id)
    })
    .await
}

async fn accept(ben: &Running, request_id: &str) -> String {
    match ben.core.accept_request(request_id).await {
        RequestAction::Started { chat_id } => chat_id,
        other => panic!("accept Ana's request: {other:?}"),
    }
}

async fn chat_with(core: &Core, peer_id: &str) -> String {
    eventually("the chat with the exact peer identity arrives", || async {
        let Chats::Ok { chats } = core.chats().await else {
            panic!("read chats");
        };
        chats
            .into_iter()
            .find(|chat| chat.contact_id.as_deref() == Some(peer_id))
            .map(|chat| chat.id)
    })
    .await
}

async fn assert_handle(core: &Core, id: &str, chat: &str, handle: &str) {
    let ContactResult::Ok { contact } = core.contact(id).await else {
        panic!("the new chat has a contact for {handle}");
    };
    assert_eq!(contact.chat_id.as_deref(), Some(chat));
    assert_eq!(contact.handle.as_deref(), Some(handle));
}

#[tokio::test]
async fn a_request_accepted_starts_the_chat() {
    let people = People::start().await;
    let (_install, laptop) = people.link_laptop(&people.ben).await;
    let (ana_id, ben_id) = (
        contact_id(&people.ana_install),
        contact_id(&people.ben_install),
    );
    let request = people.ask_ben().await;
    incoming(&laptop).await;
    let (phone_changes, laptop_changes) = (changes(&people.ben), changes(&laptop));
    let ben_chat = accept(&people.ben, &request).await;
    assert_eq!(chat_with(&people.ben.core, &ana_id).await, ben_chat);
    assert!(requests(&people.ben.core).await.is_empty());
    assert!(changes(&people.ben) > phone_changes);

    chat_with(&laptop.core, &ana_id).await;
    assert!(requests(&laptop.core).await.is_empty());
    assert!(changes(&laptop) > laptop_changes);
    let ana_chat = chat_with(&people.ana.core, &ben_id).await;
    assert_handle(&people.ana.core, &ben_id, &ana_chat, "ben").await;
    assert_handle(&people.ben.core, &ana_id, &ben_chat, "ana").await;
    send(&people.ana.core, &ana_chat, "Hi Ben").await;
    has_message(
        &people.ben.core,
        &ben_chat,
        "Hi Ben",
        MessageState::Received,
    )
    .await;
    send(&people.ben.core, &ben_chat, "Hi Ana").await;
    has_message(
        &people.ana.core,
        &ana_chat,
        "Hi Ana",
        MessageState::Received,
    )
    .await;
}

#[tokio::test]
async fn the_asker_keeps_the_handle_it_asked() {
    let people = People::start().await;
    let (_install, laptop) = people.link_laptop(&people.ana).await;
    let ben_id = contact_id(&people.ben_install);
    let request = people.ask_ben().await;

    drop(people.ana);
    let (ana, first) = observe_welcome(&people.ana_install, ben_id.clone());
    let runner = tokio::spawn(async move { ana.run().await });
    accept(&people.ben, &request).await;
    eventually("Ana's first Welcome exposes Ben's contact", || async {
        first.get().is_some().then_some(())
    })
    .await;
    assert_eq!(first.get().unwrap().as_deref(), Some("ben"));
    let laptop_chat = chat_with(&laptop.core, &ben_id).await;
    eventually(
        "the asker's linked laptop learns Ben's saved handle",
        || async {
            match laptop.core.contact(&ben_id).await {
                ContactResult::Ok { contact } if contact.handle.as_deref() == Some("ben") => {
                    Some(())
                }
                _ => None,
            }
        },
    )
    .await;
    assert_handle(&laptop.core, &ben_id, &laptop_chat, "ben").await;
    runner.abort();
}

fn cell_db(cell: &Cell) -> Connection {
    Connection::open_with_flags(cell.database(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

async fn device_id(core: &Core) -> String {
    let Devices::Ok { devices } = core.devices().await else {
        panic!("read device ids");
    };
    devices
        .into_iter()
        .find_map(|device| device.this_device.then_some(device.device_id))
        .unwrap()
}

fn next_sequence(db: &Connection, device: &str) -> i64 {
    db.query_row(
        "SELECT next_seq FROM mailboxes WHERE device_id = ?1",
        [device],
        |row| row.get(0),
    )
    .unwrap()
}

fn queued_request(db: &Connection, device: &str, from: i64) -> i64 {
    db.query_row(
        "SELECT i.seq FROM mailbox_items i JOIN mailboxes m USING (mailbox_id)
         WHERE m.device_id = ?1 AND i.seq >= ?2 AND i.kind = 'request'",
        params![device, from],
        |row| row.get(0),
    )
    .expect("the second ask really reached the stopped device's mailbox")
}

#[tokio::test]
async fn an_ignored_request_leaves_no_trace() {
    let people = People::start().await;
    let db = cell_db(&people.cell);
    let ana = device_id(&people.ana.core).await;
    let request = people.ask_ben().await;
    let before = next_sequence(&db, &ana);
    let ben_changes = changes(&people.ben);
    assert_eq!(
        people.ben.core.ignore_request(&request).await,
        RequestAction::Done
    );
    assert!(changes(&people.ben) > ben_changes);
    assert!(requests(&people.ben.core).await.is_empty());
    for device in [&people.ana, &people.ben] {
        assert!(matches!(device.core.chats().await, Chats::Ok { chats } if chats.is_empty()));
    }
    // An acknowledgement to Ana would advance this even if she read it immediately.
    assert_eq!(next_sequence(&db, &ana), before);
}

#[tokio::test]
async fn a_blocked_key_is_dropped_on_every_device() {
    let people = People::start().await;
    let (laptop_install, laptop) = people.link_laptop(&people.ben).await;
    let ana_id = contact_id(&people.ana_install);
    let request = people.ask_ben().await;
    incoming(&laptop).await;
    let laptop_changes = changes(&laptop);
    let phone = device_id(&people.ben.core).await;
    let sibling = device_id(&laptop.core).await;

    assert_eq!(
        people.ben.core.block_request(&request).await,
        RequestAction::Done
    );
    let BlockedList::Ok { entries } = people.ben.core.blocked().await else {
        panic!("read the phone's blocked list");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, ana_id);
    assert_eq!(entries[0].handle.as_deref(), Some("ana"));
    eventually(
        "the phone's block removes Ana's request on the laptop",
        || async {
            let BlockedList::Ok { entries } = laptop.core.blocked().await else {
                panic!("read the laptop's blocked list");
            };
            (entries.len() == 1 && entries[0].id == ana_id && changes(&laptop) > laptop_changes)
                .then_some(())
        },
    )
    .await;
    assert!(requests(&people.ben.core).await.is_empty());
    assert!(requests(&laptop.core).await.is_empty());

    // Stop both readers to identify the exact later request in each mailbox.
    people.ben.stop().await;
    laptop.stop().await;
    let db = cell_db(&people.cell);
    let phone_from = next_sequence(&db, &phone);
    let sibling_from = next_sequence(&db, &sibling);
    assert_eq!(people.ana.core.ask_handle("ben").await, AskHandle::Sent);
    let phone_seq = queued_request(&db, &phone, phone_from);
    let sibling_seq = queued_request(&db, &sibling, sibling_from);

    let ben = people.ben_install.start();
    let laptop = laptop_install.start();
    for (device, id, seq) in [(&ben, phone, phone_seq), (&laptop, sibling, sibling_seq)] {
        eventually("the real cell's queued request was acknowledged", || async {
            db.query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM mailbox_items i JOIN mailboxes m USING (mailbox_id)
                 WHERE m.device_id = ?1 AND i.seq = ?2)",
                params![id, seq],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
            .then_some(())
        })
        .await;
        assert!(requests(&device.core).await.is_empty());
        assert_eq!(changes(device), 0, "a dropped request is never shown");
    }
}

#[tokio::test]
async fn asking_without_a_handle_is_refused() {
    let people = People::start().await;
    let cy = make_account(&people.cell, "Cy").await;
    sleep_until(people.bindings_settle).await;
    assert_eq!(cy.core.ask_handle("ben").await, AskHandle::NoHandle);
    assert_eq!(
        people.ana.core.ask_handle("ana").await,
        AskHandle::OwnHandle
    );
}

#[tokio::test]
async fn a_request_for_an_unknown_handle_says_not_found() {
    let people = People::start().await;
    sleep_until(people.bindings_settle).await;
    assert_eq!(
        people.ana.core.ask_handle("nobody_here").await,
        AskHandle::NotFound
    );
}
