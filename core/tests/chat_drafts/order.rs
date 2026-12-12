//! A revised text takes a new place in its chat's queue, behind a member's
//! removal queued after it failed, so the removed member never gets the
//! new words (docs/guidelines/delivery.md D15–D17; ARCHITECTURE.md §4).

use flare_core::outcome::{
    ChatState, Contacts, CreateGroup, GroupChange, MessageState, ReviseText,
};

use super::composer::member;
use super::delivery::{message_post, too_large};
use super::{arrived, copies, settled, summaries};
use crate::support::people::{chat_named, connect, create_account, make_account, send};
use crate::support::proxy::Proxy;
use crate::support::{Cell, Device, eventually};

const ROOM: &str = "Fixture order room";
const WARM: &str = "Fixture before the removal";
const FAILED: &str = "Fixture refused before the removal";
const REVISED: &str = "Fixture words after the removal";

async fn joined(core: &flare_core::Core) -> String {
    eventually("the room has three people", || async {
        chat_named(core, ROOM)
            .await
            .filter(|chat| chat.state == ChatState::Active && chat.people == 3)
    })
    .await
    .id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revised_text_waits_behind_a_removal_queued_after_its_failure() {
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
    let contacts = eventually("Ben and Cy are reachable", || async {
        let Contacts::Ok { contacts } = ana.core.contacts().await else {
            return None;
        };
        let ids: Vec<_> = contacts
            .into_iter()
            .filter(|row| row.reachable)
            .map(|row| row.id)
            .collect();
        (ids.len() == 2).then_some(ids)
    })
    .await;
    let CreateGroup::Started { chat_id: room } =
        ana.core.create_group(ROOM, &contacts, false).await
    else {
        panic!("Ana creates the room");
    };
    let ben_room = joined(&ben.core).await;
    let cy_room = joined(&cy.core).await;
    let mark = proxy.seen.lock().expect("the proxy's log").len();
    send(&ana.core, &room, WARM).await;
    arrived(&cy.core, &cy_room, WARM, MessageState::Received).await;
    let path = eventually("Ana's room text was posted", || async {
        proxy.seen.lock().expect("the proxy's log")[mark..]
            .iter()
            .filter(|seen| seen.status.contains(" 202 "))
            .find_map(message_post)
            .map(str::to_owned)
    })
    .await;
    proxy.fault(&format!("POST {path} "), too_large());
    send(&ana.core, &room, FAILED).await;
    let failed = arrived(&ana.core, &room, FAILED, MessageState::Failed).await;
    let version = failed.revision.expect("the send's own refusal");
    let cy_id = member(&ana.core, &room, "Cy").await;

    // Offline, Ana removes Cy, then revises the earlier failure.
    ana.stop().await;
    let (offline, _) = ana_install.open();
    assert_eq!(
        offline.remove_members(&room, &[cy_id]).await,
        GroupChange::Done
    );
    assert!(matches!(
        offline
            .revise_failed_text(&room, &failed.id, version, REVISED, None, &[])
            .await,
        ReviseText::Queued { .. }
    ));
    drop(offline);
    let mark = proxy.seen.lock().expect("the proxy's log").len();
    let ana = ana_install.start();
    arrived(&ben.core, &ben_room, REVISED, MessageState::Received).await;
    settled(&ana.core, &room).await;
    // The removal went to the cell before the new words did.
    let order: Vec<_> = proxy.seen.lock().expect("the proxy's log")[mark..]
        .iter()
        .filter_map(|seen| {
            let path = seen.request.strip_prefix("POST /v1/groups/")?;
            (path.contains("/commits ") || path.contains("/messages "))
                .then(|| (path.contains("/commits "), seen.status.contains(" 20")))
        })
        .collect();
    let commit = order.iter().position(|(commit, ok)| *commit && *ok);
    let message = order.iter().position(|(commit, ok)| !*commit && *ok);
    assert!(
        commit
            .zip(message)
            .is_some_and(|(commit, message)| commit < message),
        "the removal precedes the revised words: {order:?}"
    );
    eventually("Cy is out of the room", || async {
        summaries(&cy.core)
            .await
            .into_iter()
            .find(|chat| chat.id == cy_room && chat.state == ChatState::Removed)
    })
    .await;
    assert_eq!(copies(&cy.core, &cy_room, REVISED).await, 0);
    assert_eq!(copies(&ben.core, &ben_room, REVISED).await, 1);
}
