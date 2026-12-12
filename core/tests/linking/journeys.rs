//! Linked-device messages, contacts and account notices against a real cell
//! (ARCHITECTURE.md D5, D12; docs/guidelines/envelopes.md E1, E4).

use flare_core::Core;
use flare_core::outcome::{
    Contact, ContactResult, Contacts, CreateGroup, Event, MarkVerified, MessageState, Notice,
    NoticeKind, Notices, Verification,
};
use rusqlite::{Connection, OpenFlags};

use crate::support::devices::{link_device, link_install};
use crate::support::people::{chat_named, connect, has_message, make_account, send};
use crate::support::{Cell, Device, Running, eventually};

async fn reachable(core: &Core, name: &str) -> Contact {
    eventually(&format!("{name} is a reachable contact"), || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.reachable && contact.name.as_deref() == Some(name))
    })
    .await
}

async fn verification(core: &Core, id: &str) -> Verification {
    match core.contact(id).await {
        ContactResult::Ok { contact } => contact.verification,
        other => panic!("contact {id} not found: {other:?}"),
    }
}

#[tokio::test]
async fn a_linked_device_reads_new_messages_in_a_one_to_one_and_a_group() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (_, ben_direct) = connect(&ana, &ben).await;
    let ben_id = reachable(&ana.core, "Ben").await.id;
    assert_eq!(
        ana.core.mark_verified(&ben_id, None).await,
        MarkVerified::Verified
    );
    let created = ana
        .core
        .create_group("Hike", std::slice::from_ref(&ben_id), false)
        .await;
    assert!(
        matches!(created, CreateGroup::Started { .. }),
        "{created:?}"
    );
    let ben_group = eventually("Ben joins Hike", || chat_named(&ben.core, "Hike")).await;

    let laptop = link_device(&cell, &ana, "Laptop").await;
    let laptop_direct = eventually("Laptop shows the Ben conversation", || {
        chat_named(&laptop.core, "Ben")
    })
    .await;
    let laptop_group = eventually("Laptop shows Hike", || chat_named(&laptop.core, "Hike")).await;
    for (ben_chat, laptop_chat, question, reply) in [
        (&ben_direct, &laptop_direct.id, "Can you talk?", "I'm here."),
        (
            &ben_group.id,
            &laptop_group.id,
            "Ready to hike?",
            "See you there.",
        ),
    ] {
        send(&ben.core, ben_chat, question).await;
        has_message(&laptop.core, laptop_chat, question, MessageState::Received).await;
        send(&laptop.core, laptop_chat, reply).await;
        has_message(&ben.core, ben_chat, reply, MessageState::Received).await;
    }
    assert_eq!(
        verification(&ana.core, &ben_id).await,
        Verification::Verified
    );
    assert_eq!(
        verification(&laptop.core, &ben_id).await,
        Verification::Unverified,
        "verification is local to the device that compared the safety number"
    );
}

fn minted_reach(db: &Connection, identity: &[u8]) -> i64 {
    db.query_row(
        "SELECT COALESCE((SELECT minted FROM contact_reach_usage WHERE identity_key = ?1), 0)",
        [identity],
        |row| row.get(0),
    )
    .unwrap()
}

#[tokio::test]
async fn a_contact_made_after_linking_reaches_the_linked_device() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let install = Device::new(&cell.addr);
    link_install(&install, &ana, "Laptop").await;

    // Only Ana exists yet. Capture the account's cumulative mint counter,
    // which detects replacement grants as well as simultaneous duplicates.
    let db =
        Connection::open_with_flags(cell.database(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let identity: Vec<u8> = db
        .query_row("SELECT identity_key FROM accounts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(minted_reach(&db, &identity), 0);

    let cy = make_account(&cell, "Cy").await;
    connect(&ana, &cy).await;
    let contact = reachable(&ana.core, "Cy").await;
    reachable(&cy.core, "Ana").await;
    assert_eq!(
        minted_reach(&db, &identity),
        1,
        "Ana granted reach while the laptop was offline"
    );

    let laptop = install.start();
    let synced = reachable(&laptop.core, "Cy").await;
    assert_eq!(synced.id, contact.id);
    assert_eq!(
        minted_reach(&db, &identity),
        1,
        "the laptop must not mint another grant"
    );
}

async fn notices(core: &Core) -> Vec<Notice> {
    let Notices::Ok { notices } = core.notices().await else {
        panic!("the device lists its notices");
    };
    notices
}

async fn setting_arrives(device: &Running, value: &str) {
    eventually("the own-group delivery marker arrives", || async {
        (device
            .core
            .shared_setting("receipts")
            .await
            .unwrap()
            .as_deref()
            == Some(value))
        .then_some(())
    })
    .await;
}

#[tokio::test]
async fn the_other_devices_are_told() {
    let cell = Cell::start().await;
    let original = make_account(&cell, "Ana").await;
    let phone = link_device(&cell, &original, "Phone").await;
    eventually(
        "the original device queues the first link notice",
        || async {
            original
                .events
                .lock()
                .unwrap()
                .contains(&Event::DevicesChanged)
                .then_some(())
        },
    )
    .await;
    original
        .core
        .set_shared_setting("receipts", "off")
        .await
        .unwrap();
    setting_arrives(&phone, "off").await;

    let install = Device::new(&cell.addr);
    link_install(&install, &phone, "Laptop").await;
    let laptop = install.start();
    eventually("the original device sees that Laptop joined", || async {
        notices(&original.core)
            .await
            .into_iter()
            .find(|notice| notice.event == NoticeKind::DeviceLinked && notice.name == "Laptop")
    })
    .await;
    let tablet = link_device(&cell, &phone, "Tablet").await;
    let notice = eventually("Laptop sees the Tablet link notice", || async {
        notices(&laptop.core)
            .await
            .into_iter()
            .find(|notice| notice.event == NoticeKind::DeviceLinked && notice.name == "Tablet")
    })
    .await;
    assert_eq!(notice.approved_on, "Phone");

    // The notice was queued before this own-group message. Check absence
    // only once both receivers have processed that more recent message.
    phone
        .core
        .set_shared_setting("receipts", "on")
        .await
        .unwrap();
    setting_arrives(&laptop, "on").await;
    setting_arrives(&tablet, "on").await;
    assert!(notices(&tablet.core).await.is_empty());
    assert!(notices(&phone.core).await.is_empty());
    assert_eq!(
        notices(&laptop.core).await.as_slice(),
        std::slice::from_ref(&notice)
    );
    let heard = Event::AccountNotice {
        notice_id: notice.id.clone(),
    };
    assert_eq!(
        laptop
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event == heard)
            .count(),
        1
    );

    laptop.stop().await;
    let (reopened, _) = install.open();
    assert_eq!(notices(&reopened).await, vec![notice]);
}
