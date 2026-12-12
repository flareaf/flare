//! History for a linked device against a real cell (ARCHITECTURE.md D12; Q11).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![cfg(feature = "test-clock")]

#[path = "../support/mod.rs"]
mod support;

mod mailbox;
mod quiet;
mod recovery;
mod retry;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flare_core::outcome::{
    ChatSummary, ConfirmLink, Devices, HistoryState, MarkRead, Message, MessageState, Messages,
    SendHistory,
};
use flare_core::{Core, TestClock};
use support::devices::{approve_link, link_install, open_window, wait_for_offer};
use support::people::{chat_named, connect, create_account, has_message, send};
use support::{Cell, Device, Running, eventually};

const DAY: u64 = 24 * 60 * 60;
const JITTER: u64 = 10 * 60;
const BEFORE: &str = "before the device linked";
const BEN: &str = "Ben";
const LAPTOP: &str = "Laptop";
const TABLET: &str = "Tablet";

struct Conversation {
    cell: Cell,
    phone_install: Device,
    phone: Running,
    phone_chat: String,
    ben_install: Device,
    ben: Running,
    ben_chat: String,
    clock: TestClock,
}

impl Conversation {
    async fn new() -> Self {
        let cell = Cell::start_with(&[("FLARE_BLOB_MIN_FREE_BYTES", "1")]).await;
        let clock = TestClock::new();
        let phone_install = Device::new(&cell.addr).with_clock(clock.clone());
        let phone = phone_install.start();
        create_account(&phone.core, "Ana").await;
        let ben_install = Device::new(&cell.addr);
        let ben = ben_install.start();
        create_account(&ben.core, BEN).await;
        let (phone_chat, ben_chat) = connect(&phone, &ben).await;
        send(&phone.core, &phone_chat, BEFORE).await;
        has_message(&phone.core, &phone_chat, BEFORE, MessageState::Sent).await;
        has_message(&ben.core, &ben_chat, BEFORE, MessageState::Received).await;
        Self {
            cell,
            phone_install,
            phone,
            phone_chat,
            ben_install,
            ben,
            ben_chat,
            clock,
        }
    }

    async fn tablet_with_history(&self) -> (Device, Running) {
        let install = self.install();
        link_install(&install, &self.phone, TABLET).await;
        let tablet = install.start();
        let id = this_device(&tablet.core).await;
        outgoing(&self.phone.core, TABLET, &id).await;
        send_now(&self.phone.core, &id).await;
        imported(&tablet.core, &chat(&tablet.core).await.id).await;
        settled(&self.phone.core, &id).await;
        (install, tablet)
    }

    fn install(&self) -> Device {
        Device::new(&self.cell.addr).with_clock(self.clock.clone())
    }
}

async fn chat(core: &Core) -> ChatSummary {
    eventually("the linked device's chat Welcome has arrived", || {
        chat_named(core, BEN)
    })
    .await
}

async fn this_device(core: &Core) -> String {
    eventually("the device's registered identifier is listed", || async {
        let Devices::Ok { devices } = core.devices().await else {
            return None;
        };
        devices
            .into_iter()
            .find(|device| device.this_device)
            .map(|device| device.device_id)
    })
    .await
}

async fn outgoing(core: &Core, name: &str, target: &str) -> u64 {
    eventually(
        "the older device offers history for the admitted device",
        || async {
            match core.history_state().await {
                HistoryState::Outgoing {
                    device,
                    device_id,
                    due_at,
                } if device == name && device_id == target => Some(due_at),
                _ => None,
            }
        },
    )
    .await
}

async fn send_now(core: &Core, target: &str) {
    let result = core.send_history(target).await;
    assert!(
        matches!(result, SendHistory::Sent | SendHistory::Pending),
        "the eligible older device can send now: {result:?}"
    );
}

async fn settled(core: &Core, target: &str) {
    eventually(
        "the sender no longer offers this device's history",
        || async { matches!(core.history_state().await, HistoryState::None).then_some(()) },
    )
    .await;
    assert!(matches!(
        core.send_history(target).await,
        SendHistory::AlreadySent
    ));
}

async fn page(core: &Core, chat_id: &str, before: Option<&str>) -> (ChatSummary, Vec<Message>) {
    let result = core.messages(chat_id, before, None).await;
    let Messages::Ok { chat, messages, .. } = result else {
        panic!("cannot read the timeline before {before:?}: {result:?}");
    };
    (
        chat,
        messages
            .into_iter()
            .filter(|message| message.system.is_none())
            .collect(),
    )
}

fn texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.text.as_str())
        .collect()
}

async fn delivered(core: &Core, id: &str, text: &str) -> Message {
    eventually(
        "the expected message appears in the local timeline",
        || async {
            page(core, id, None)
                .await
                .1
                .into_iter()
                .find(|message| message.text == text)
        },
    )
    .await
}

async fn imported(core: &Core, id: &str) {
    delivered(core, id, BEFORE).await;
    assert!(matches!(
        core.history_state().await,
        HistoryState::None | HistoryState::Outgoing { .. }
    ));
}

#[tokio::test]
async fn history_waits_a_day_then_arrives() {
    const READ: &str = "already read on the laptop";
    const BOUNDARY: &str = "newer label in the read segment";
    const DELAYED: &str = "unread with a timestamp before the read boundary";

    let Conversation {
        cell,
        phone_install,
        phone,
        phone_chat,
        ben_install,
        ben,
        ben_chat,
        clock,
    } = Conversation::new().await;
    let install = Device::new(&cell.addr).with_clock(clock.clone());
    // Stop the approver before the target even registers. Only its durable
    // approval can supply provenance when it starts again and admits it.
    let (unconfirmed, _) = install.open();
    let (attempt, link) = open_window(&unconfirmed, LAPTOP).await;
    let comparison = approve_link(&phone.core, &link).await;
    wait_for_offer(&unconfirmed, &attempt).await;
    phone.stop().await;
    assert!(matches!(
        unconfirmed.confirm_link(&attempt, &comparison).await,
        ConfirmLink::Linked { .. }
    ));
    drop(unconfirmed);
    let phone = phone_install.start();
    let laptop = install.start();
    let target = this_device(&laptop.core).await;
    let laptop_chat = chat(&laptop.core).await.id;
    let due = outgoing(&phone.core, LAPTOP, &target).await;
    assert!((DAY..=DAY + JITTER).contains(&due));
    assert!(matches!(
        laptop.core.history_state().await,
        HistoryState::Incoming { due_at } if due_at >= DAY
    ));

    send(&ben.core, &ben_chat, READ).await;
    let read = delivered(&laptop.core, &laptop_chat, READ).await;
    assert_eq!(page(&laptop.core, &laptop_chat, None).await.0.unread, 1);

    // Ben's stopped mailbox and outbox let a genuine text queue before the
    // read boundary but arrive afterwards, without changing signing time.
    ben.stop().await;
    let (offline_ben, _) = ben_install.open();
    send(&offline_ben, &ben_chat, DELAYED).await;
    let staged = delivered(&offline_ben, &ben_chat, DELAYED).await;
    drop(offline_ben);
    eventually(
        "wall time passes the already queued text's timestamp",
        || async {
            (SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
                > u128::from(staged.at))
            .then_some(())
        },
    )
    .await;

    // Reopen before the deadline. The recorded admission, not the restart's
    // time, must determine when the older device becomes eligible.
    phone.stop().await;
    clock.advance(Duration::from_secs(due - 1));
    let phone = phone_install.start();
    assert_eq!(outgoing(&phone.core, LAPTOP, &target).await, due);
    send(&phone.core, &phone_chat, BOUNDARY).await;
    let boundary = delivered(&laptop.core, &laptop_chat, BOUNDARY).await;
    assert_eq!(laptop.core.mark_read(&laptop_chat).await, MarkRead::Ok);
    assert_eq!(page(&laptop.core, &laptop_chat, None).await.0.unread, 0);
    let _ben = ben_install.start();
    let delayed = delivered(&laptop.core, &laptop_chat, DELAYED).await;
    assert!(delayed.at < boundary.at && delayed.order > boundary.order);
    let live = [read, boundary, delayed];
    let cursor = live[1].cursor.as_str();
    let (summary, before_import) = page(&laptop.core, &laptop_chat, None).await;
    assert_eq!(texts(&before_import), [READ, BOUNDARY, DELAYED]);
    assert_eq!(summary.unread, 1);
    assert!(matches!(
        laptop.core.history_state().await,
        HistoryState::Incoming { .. }
    ));
    assert_eq!(
        texts(&page(&laptop.core, &laptop_chat, Some(cursor)).await.1),
        [READ]
    );

    clock.advance(Duration::from_secs(2));
    imported(&laptop.core, &laptop_chat).await;
    let (summary, after_import) = page(&laptop.core, &laptop_chat, None).await;
    assert_eq!(texts(&after_import), [BEFORE, READ, BOUNDARY, DELAYED]);
    assert_eq!(summary.unread, 1);
    assert_eq!(after_import[1..], live);
    assert_eq!(
        texts(&page(&laptop.core, &laptop_chat, Some(cursor)).await.1),
        [BEFORE, READ]
    );
}

#[tokio::test]
async fn send_history_now_skips_the_wait_only_for_the_named_device() {
    let fixture = Conversation::new().await;
    let laptop_install = fixture.install();
    link_install(&laptop_install, &fixture.phone, LAPTOP).await;
    let laptop = laptop_install.start();
    let target = this_device(&laptop.core).await;
    outgoing(&fixture.phone.core, LAPTOP, &target).await;

    let other_install = fixture.install();
    link_install(&other_install, &fixture.phone, TABLET).await;
    let (stopped_tablet, _) = other_install.open();
    let other_target = this_device(&stopped_tablet).await;
    drop(stopped_tablet);
    let own_group = mailbox::group_ids(&fixture.phone_install, &fixture.phone_chat).0;
    mailbox::pending_welcome(&fixture.cell, &other_target, &own_group).await;
    let pending_before_send = mailbox::next_sequence(&fixture.cell, &other_target);

    send_now(&fixture.phone.core, &target).await;
    imported(&laptop.core, &chat(&laptop.core).await.id).await;
    let non_target_pointer = *mailbox::own_messages(
        &fixture.cell,
        &other_target,
        &own_group,
        pending_before_send,
    )
    .last()
    .expect("the non-target also received own-group traffic");

    let tablet = other_install.start();
    let tablet_chat = chat(&tablet.core).await.id;
    mailbox::acknowledged(&fixture.cell, &other_target, non_target_pointer).await;
    assert!(matches!(
        tablet.core.send_history(&target).await,
        SendHistory::NotAllowed
    ));
    assert!(matches!(
        tablet.core.send_history(&other_target).await,
        SendHistory::NotAllowed
    ));
    assert!(matches!(
        tablet.core.history_state().await,
        HistoryState::Incoming { due_at } if due_at >= DAY
    ));
    assert!(page(&tablet.core, &tablet_chat, None).await.1.is_empty());
}

#[tokio::test]
async fn the_first_sender_wins_even_if_it_did_not_approve_the_link() {
    let fixture = Conversation::new().await;
    let (_tablet_install, tablet) = fixture.tablet_with_history().await;

    let laptop_install = fixture.install();
    link_install(&laptop_install, &fixture.phone, LAPTOP).await;
    let laptop = laptop_install.start();
    let target = this_device(&laptop.core).await;
    outgoing(&fixture.phone.core, LAPTOP, &target).await;
    outgoing(&tablet.core, LAPTOP, &target).await;
    let laptop_chat = chat(&laptop.core).await.id;
    laptop.stop().await;

    send_now(&tablet.core, &target).await;
    // The phone observes the offer while the recipient cannot send a receipt.
    settled(&fixture.phone.core, &target).await;
    settled(&tablet.core, &target).await;
    fixture.phone.stop().await;
    let (restarted, _) = fixture.phone_install.open();
    assert_eq!(
        restarted.send_history(&target).await,
        SendHistory::AlreadySent
    );
    let laptop = laptop_install.start();
    imported(&laptop.core, &laptop_chat).await;
    assert_eq!(
        texts(&page(&laptop.core, &laptop_chat, None).await.1),
        [BEFORE]
    );
}
