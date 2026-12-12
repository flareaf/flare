//! Wake and foreground handoff on a real cell (docs/app-push.md; D2, E3; F3/F5).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "drain/edits.rs"]
mod edits;
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use flare_core::notify::{
    Drained, Notification, NotificationKind, Preview, SetNotificationSettings, drain_headless,
};
use flare_core::outcome::{
    ConnectionState, Devices, Event, Message, MessageState, Messages, NotifyLevel, Send, SetNotify,
};
use flare_core::secrets::{SecretError, SecretStore};
use flare_core::{Core, Draft, Settings};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use support::people::{connect, create_account, has_message, make_account, only_chat, send};
use support::{Cell, Device, Running, eventually};
use tokio::time::timeout;

const BUDGET: Duration = Duration::from_secs(10);

struct Conversation {
    ana: Running,
    ben: Running,
    phone: Device,
    ana_chat: String,
    ben_chat: String,
    cell: Cell,
}

impl Conversation {
    async fn start() -> Self {
        let cell = Cell::start().await;
        let ana = make_account(&cell, "Ana").await;
        let phone = Device::new(&cell.addr);
        let ben = phone.start();
        create_account(&ben.core, "Ben").await;
        let (ana_chat, ben_chat) = connect(&ana, &ben).await;
        Self {
            ana,
            ben,
            phone,
            ana_chat,
            ben_chat,
            cell,
        }
    }

    async fn send_to_ben(&self, text: &str) {
        delivered_to_cell(&self.ana, &self.ana_chat, text).await;
    }
}

async fn delivered_to_cell(sender: &Running, chat: &str, text: &str) {
    send(&sender.core, chat, text).await;
    has_message(&sender.core, chat, text, MessageState::Sent).await;
}

async fn received(reader: &Running, chat: &str, text: &str) {
    has_message(&reader.core, chat, text, MessageState::Received).await;
}

async fn headless(phone: &Device, within: Duration) -> Drained {
    let vault = phone.secrets.get("account").unwrap().unwrap();
    drain_headless(phone.dir.path().to_path_buf(), vault, within).await
}

fn completed(result: Drained, expected_unread: u32) -> Vec<Notification> {
    let Drained::Ok {
        notifications,
        unread,
        complete: true,
    } = result
    else {
        panic!("the cell finished its finite stream: {result:?}");
    };
    assert_eq!(unread, expected_unread);
    notifications
}

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("the local chat is readable");
    };
    messages
}

async fn this_device(core: &Core) -> String {
    let Devices::Ok { devices } = core.devices().await else {
        panic!("read Ben's device id");
    };
    devices
        .into_iter()
        .find(|d| d.this_device)
        .unwrap()
        .device_id
}

fn cell_db(cell: &Cell) -> Connection {
    let db =
        Connection::open_with_flags(cell.database(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.busy_timeout(Duration::from_secs(1)).unwrap();
    db
}

fn next_seq(cell: &Cell, device: &str) -> i64 {
    cell_db(cell)
        .query_row(
            "SELECT next_seq FROM mailboxes WHERE device_id = ?1",
            [device],
            |row| row.get(0),
        )
        .unwrap()
}

fn queued_message(cell: &Cell, device: &str, from: i64) -> Option<i64> {
    cell_db(cell)
        .query_row(
            "SELECT i.seq FROM mailbox_items i JOIN mailboxes m USING (mailbox_id)
             WHERE m.device_id = ?1 AND i.seq >= ?2 AND i.kind = 'message' ORDER BY i.seq LIMIT 1",
            params![device, from],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

#[tokio::test]
async fn a_drain_stores_acks_and_draws_name_and_message() {
    let chat = Conversation::start().await;
    let device = this_device(&chat.ben.core).await;
    chat.ben.core.pause().await;
    let from = next_seq(&chat.cell, &device);
    chat.send_to_ben("running late").await;
    drop(chat.ben);
    assert!(queued_message(&chat.cell, &device, from).is_some());

    let notices = completed(headless(&chat.phone, BUDGET).await, 1);
    let [notice] = notices.as_slice() else {
        panic!("one message from this wake: {notices:?}");
    };
    assert_eq!(notice.kind, NotificationKind::Message);
    assert_eq!(notice.chat_id, chat.ben_chat);
    assert_eq!(notice.title, "Ana");
    assert_eq!(notice.body, "running late");
    assert!(
        queued_message(&chat.cell, &device, from).is_none(),
        "the finite reader acked the real cell"
    );

    let ben = chat.phone.start();
    let messages = timeline(&ben.core, &chat.ben_chat).await;
    let mut received = messages.iter().filter(|m| m.text == "running late");
    let message = received
        .next()
        .expect("the restarted app already has the message");
    assert!(received.next().is_none(), "the store has only one copy");
    assert_eq!(message.id, notice.id);
    assert_eq!(message.state, MessageState::Received);
}

#[tokio::test]
async fn name_only_and_new_message_hide_what_they_should() {
    let chat = Conversation::start().await;
    for (preview, text, title, unread) in [
        (Preview::NameOnly, "the gate code", "Ana", 1),
        (Preview::NewMessage, "the room number", "Flare", 2),
    ] {
        assert_eq!(
            chat.ben.core.set_notification_settings(preview, true).await,
            SetNotificationSettings::Ok
        );
        chat.ben.core.pause().await;
        chat.send_to_ben(text).await;
        let notices = completed(headless(&chat.phone, BUDGET).await, unread);
        let [notice] = notices.as_slice() else {
            panic!("show the arrival once under {preview:?}");
        };
        assert_eq!(notice.title, title);
        assert_eq!(notice.body, "New message");
        chat.ben.core.resume();
        let row = only_chat(&chat.ben.core).await.unwrap();
        let last = row.last.unwrap();
        assert_eq!(last.text, text, "privacy only changes the notice");
    }
}

#[tokio::test]
async fn a_drain_while_the_app_holds_the_store_is_busy() {
    let chat = Conversation::start().await;
    let budget = Duration::from_millis(500);
    let (same_install, other_runtime) = tokio::join!(
        chat.ben.core.drain_once(budget),
        headless(&chat.phone, budget)
    );
    assert_eq!(same_install, Drained::Busy);
    assert_eq!(other_runtime, Drained::Busy);
    chat.send_to_ben("the app still follows").await;
    received(&chat.ben, &chat.ben_chat, "the app still follows").await;
}

#[tokio::test]
async fn pause_closes_the_stream_and_lets_a_drain_in() {
    let chat = Conversation::start().await;
    eventually("Ben follows the mailbox", || async {
        (chat.ben.core.connection().state == ConnectionState::Online).then_some(())
    })
    .await;
    let draining = chat.ben.core.drain_once(BUDGET);
    tokio::pin!(draining);
    assert!(
        timeout(Duration::from_millis(100), &mut draining)
            .await
            .is_err(),
        "the drain waits for the foreground writer to leave"
    );
    timeout(Duration::from_secs(1), chat.ben.core.pause())
        .await
        .unwrap();
    assert_eq!(chat.ben.core.connection().state, ConnectionState::Offline);
    chat.send_to_ben("between trains").await;
    let notices = completed(draining.await, 1);
    let [notice] = notices.as_slice() else {
        panic!("a paused Core can drain without reopening its app slot");
    };
    assert_eq!(notice.body, "between trains");
    assert_eq!(chat.ben.core.connection().state, ConnectionState::Offline);

    chat.ben.core.resume();
    chat.send_to_ben("at the door").await;
    received(&chat.ben, &chat.ben_chat, "at the door").await;
    let messages = timeline(&chat.ben.core, &chat.ben_chat).await;
    for text in ["between trains", "at the door"] {
        assert_eq!(messages.iter().filter(|m| m.text == text).count(), 1);
    }

    let answer = Draft {
        text: "see you soon".into(),
        reply_to: Some(notice.id.clone()),
        ..Draft::default()
    };
    assert!(matches!(
        chat.ben.core.send(&chat.ben_chat, answer).await,
        Send::Queued { .. }
    ));
    received(&chat.ana, &chat.ana_chat, "see you soon").await;
    let replies = timeline(&chat.ana.core, &chat.ana_chat).await;
    let reply = replies.iter().find(|m| m.text == "see you soon").unwrap();
    assert_eq!(reply.reply_to.as_ref().unwrap().id, notice.id);
}

#[tokio::test]
async fn a_drain_at_its_deadline_reports_incomplete_and_acks_nothing() {
    let chat = Conversation::start().await;
    let device = this_device(&chat.ben.core).await;
    chat.ben.core.pause().await;
    let from = next_seq(&chat.cell, &device);
    chat.send_to_ben("wait for the app").await;
    let queued = queued_message(&chat.cell, &device, from).expect("the message reached the cell");

    assert_eq!(
        headless(&chat.phone, Duration::ZERO).await,
        Drained::Ok {
            notifications: Vec::new(),
            unread: 0,
            complete: false,
        }
    );
    assert_eq!(queued_message(&chat.cell, &device, from), Some(queued));
    chat.ben.core.resume();
    received(&chat.ben, &chat.ben_chat, "wait for the app").await;
}

#[tokio::test]
async fn muted_and_mentions_only_chats_keep_unread_without_a_notification() {
    let chat = Conversation::start().await;
    for (level, text, unread) in [
        (NotifyLevel::Mentions, "nothing mentioning you", 1),
        (NotifyLevel::None, "delivered silently", 2),
    ] {
        assert_eq!(
            chat.ben.core.set_notify(&chat.ben_chat, level).await,
            SetNotify::Ok
        );
        chat.ben.core.pause().await;
        chat.send_to_ben(text).await;
        assert!(completed(headless(&chat.phone, BUDGET).await, unread).is_empty());
        chat.ben.core.resume();
        let row = only_chat(&chat.ben.core).await.unwrap();
        assert_eq!(row.last.unwrap().text, text);
    }
}

#[tokio::test]
async fn resume_tells_the_screens_to_refetch() {
    let chat = Conversation::start().await;
    chat.ben.core.pause().await;
    chat.send_to_ben("the newer last line").await;
    assert_eq!(completed(headless(&chat.phone, BUDGET).await, 1).len(), 1);
    chat.ben.events.lock().unwrap().clear();

    chat.ben.core.resume();
    {
        let events = chat.ben.events.lock().unwrap();
        assert!(events.contains(&Event::ChatsChanged));
        assert!(events.contains(&Event::NeedsYouChanged));
    }
    let row = only_chat(&chat.ben.core).await.unwrap();
    assert_eq!(row.last.unwrap().text, "the newer last line");
    assert_eq!(row.unread, 1);
}

struct RefusingKeychain(SecretError);

impl SecretStore for RefusingKeychain {
    fn get(&self, _: &str) -> Result<Option<Vec<u8>>, SecretError> {
        Err(self.0)
    }

    fn put(&self, _: &str, _: &[u8]) -> Result<(), SecretError> {
        Err(self.0)
    }

    fn delete(&self, _: &str) -> Result<(), SecretError> {
        Err(self.0)
    }
}

#[tokio::test]
async fn missing_locked_and_unavailable_accounts_are_distinct() {
    let cell = Cell::start().await;
    let phone = Device::new(&cell.addr);
    let (core, _) = phone.open();
    assert_eq!(core.drain_once(BUDGET).await, Drained::NoAccount);

    for (error, expected) in [
        (SecretError::Locked, Drained::Locked),
        (SecretError::Unavailable, Drained::Failed),
    ] {
        let core = Core::new(
            Settings {
                data_dir: phone.dir.path().to_path_buf(),
                cell: phone.addr.clone(),
                server: "test.server".into(),
            },
            Arc::new(RefusingKeychain(error)),
            Box::new(|_| {}),
        );
        assert_eq!(core.drain_once(BUDGET).await, expected);
    }
}
