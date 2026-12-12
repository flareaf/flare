//! A send that may already be at the cell is never sealed again for a new
//! epoch: after an unanswered post, a `group_moved_on` leaves it failed and
//! unresolved, and Retry replays the very frame, so no member added since
//! gets it (docs/guidelines/delivery.md D15–D17; ARCHITECTURE.md §4).

use std::sync::Arc;

use flare_core::Core;
use flare_core::outcome::{ChatState, Contacts, CreateGroup, GroupChange, MessageState, Retry};
use tokio::sync::Notify;

use super::delivery::message_post;
use super::{arrived, copies, settled};
use crate::support::people::{chat_named, connect, create_account, make_account, send};
use crate::support::proxy::{BlobFault, Proxy};
use crate::support::{Cell, Device, eventually};

const ROOM: &str = "Fixture epoch room";
const WARM: &str = "Fixture before the lost answer";
const MAYBE: &str = "Fixture taken, then told the group moved on";

async fn contact(core: &Core, name: &str) -> String {
    eventually(&format!("{name} is reachable"), || async {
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

async fn joined(core: &Core, people: u32) -> String {
    eventually(&format!("the room has {people} people"), || async {
        chat_named(core, ROOM)
            .await
            .filter(|chat| chat.state == ChatState::Active && chat.people == people)
    })
    .await
    .id
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_send_is_never_resealed_for_a_new_epoch() {
    let cell = Cell::start().await;
    let proxy = Proxy::start_streaming_mailbox(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let ana_install = Device::new(&addr);
    let ana = ana_install.start();
    create_account(&ana.core, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    connect(&ana, &ben).await;
    connect(&ana, &cy).await;
    let ben_id = contact(&ana.core, "Ben").await;
    let cy_id = contact(&ana.core, "Cy").await;
    let CreateGroup::Started { chat_id: room } =
        ana.core.create_group(ROOM, &[ben_id], false).await
    else {
        panic!("Ana creates the room");
    };
    let ben_room = joined(&ben.core, 2).await;
    let mark = proxy.seen.lock().expect("the proxy's log").len();
    send(&ana.core, &room, WARM).await;
    arrived(&ben.core, &ben_room, WARM, MessageState::Received).await;
    let path = eventually("Ana's room text was posted", || async {
        proxy.seen.lock().expect("the proxy's log")[mark..]
            .iter()
            .filter(|seen| seen.status.contains(" 202 "))
            .find_map(message_post)
            .map(str::to_owned)
    })
    .await;
    let post = format!("POST {path} ");

    // The cell takes the post but its answer is lost; the retry is told the
    // group moved on, as a cell whose one-day answer is gone would say.
    let (arrived_at, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    proxy.fault(
        &post,
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived_at),
            release: Arc::clone(&release),
        },
    );
    proxy.fault(
        &post,
        BlobFault::Refuse {
            status: 409,
            code: "group_moved_on",
            retry_after: None,
            after_forward: false,
        },
    );
    tokio::spawn(async move {
        arrived_at.notified().await;
        release.notify_one();
    });
    let mark = proxy.seen.lock().expect("the proxy's log").len();
    send(&ana.core, &room, MAYBE).await;
    arrived(&ben.core, &ben_room, MAYBE, MessageState::Received).await;
    let failed = arrived(&ana.core, &room, MAYBE, MessageState::Failed).await;
    assert!(failed.revision.is_none(), "unresolved, not revisable");
    let posts = |from: usize| -> Vec<_> {
        proxy.seen.lock().expect("the proxy's log")[from..]
            .iter()
            .filter(|seen| seen.request.starts_with(&post))
            .map(|seen| (seen.status.clone(), seen.message_wire.clone()))
            .collect()
    };
    // Exactly the lost post and the refused retry: no reseal followed.
    let before = posts(mark);
    assert_eq!(before.len(), 2, "{before:?}");
    assert!(before[0].1.is_some() && before[0].1 == before[1].1);
    assert!(before[1].0.contains(" 409 "));
    let frame = before[0].1.clone();

    // Cy joins afterwards; Retry replays the frame the cell already took.
    let added = proxy.seen.lock().expect("the proxy's log").len();
    assert_eq!(
        ana.core.add_members(&room, &[cy_id]).await,
        GroupChange::Done
    );
    let cy_room = joined(&cy.core, 3).await;
    assert!(matches!(
        ana.core.retry(&room, &failed.id).await,
        Retry::Queued { .. }
    ));
    arrived(&ana.core, &room, MAYBE, MessageState::Sent).await;
    settled(&ana.core, &room).await;
    let after = posts(added);
    assert!(
        after
            .iter()
            .any(|(status, wire)| *wire == frame && status.contains(" 202 ")),
        "the very frame is replayed and answered: {after:?}"
    );
    assert_eq!(copies(&cy.core, &cy_room, MAYBE).await, 0);
    assert_eq!(copies(&ben.core, &ben_room, MAYBE).await, 1);
}
