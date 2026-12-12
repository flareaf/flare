//! Ring 1's real-cell journey (docs/threesix-lineage.md ring 1; ARCHITECTURE.md §7; observability.md O1).
#![allow(clippy::unwrap_used, clippy::panic)]

mod support;

use flare_core::outcome::{
    AccountState, Devices, MessageState, Messages, NoticeKind, Notices, RemoveDevice,
};
use support::devices::link_device;
use support::people::{connect, has_message, make_account, only_chat, send};
use support::{Cell, eventually};

#[tokio::test]
async fn two_clients_exchange_messages_survive_link_and_removal_without_logging_text() {
    const ANA: &str = "Ring One Ana Copper";
    const BEN: &str = "Ring One Ben Slate";
    const SIBLING: &str = "Ring One Sibling Pine";
    const REMOVED: &str = "Ring One Removed Moss";
    const FIRST: &str = "ring one original message crimson inlet";
    const LINKED: &str = "ring one linked message blue ridge";
    const AFTER: &str = "ring one retained message violet harbor";
    const REPLY: &str = "ring one sibling reply grey field";
    let cell = Cell::start().await;
    let ana = make_account(&cell, ANA).await;
    let ben = make_account(&cell, BEN).await;
    let (direct, peer_direct) = connect(&ana, &ben).await;
    send(&ana.core, &direct, FIRST).await;
    has_message(&ben.core, &peer_direct, FIRST, MessageState::Received).await;

    let sibling = link_device(&cell, &ana, SIBLING).await;
    let sibling_chat = only_chat(&sibling.core).await.unwrap().id;
    let removed = link_device(&cell, &ana, REMOVED).await;
    let removed_chat = only_chat(&removed.core).await.unwrap().id;
    let Devices::Ok { devices } = removed.core.devices().await else {
        panic!("the linked device shows its signed roster");
    };
    let id = &devices
        .iter()
        .find(|device| device.this_device)
        .unwrap()
        .device_id;
    eventually(
        "the non-approving sibling gets the new-device notice",
        || async {
            let Notices::Ok { notices } = sibling.core.notices().await else {
                return None;
            };
            notices
                .iter()
                .any(|notice| {
                    notice.event == NoticeKind::DeviceLinked
                        && notice.name == REMOVED
                        && notice.device_id.as_deref() == Some(id)
                })
                .then_some(())
        },
    )
    .await;
    send(&ben.core, &peer_direct, LINKED).await;
    for (core, chat) in [
        (&ana.core, &direct),
        (&sibling.core, &sibling_chat),
        (&removed.core, &removed_chat),
    ] {
        has_message(core, chat, LINKED, MessageState::Received).await;
    }

    assert!(matches!(
        ana.core.remove_device(id).await,
        RemoveDevice::Removing | RemoveDevice::Removed
    ));
    eventually("the exact device loses access", || async {
        matches!(
            removed.core.account().await,
            AccountState::DeviceAccessLost { .. }
        )
        .then_some(())
    })
    .await;
    eventually("the removal settles in the owner roster", || async {
        let Devices::Ok { devices } = ana.core.devices().await else {
            return None;
        };
        devices
            .iter()
            .all(|device| device.device_id != *id)
            .then_some(())
    })
    .await;
    send(&ben.core, &peer_direct, AFTER).await;
    has_message(&ana.core, &direct, AFTER, MessageState::Received).await;
    has_message(&sibling.core, &sibling_chat, AFTER, MessageState::Received).await;
    send(&sibling.core, &sibling_chat, REPLY).await;
    has_message(&ben.core, &peer_direct, REPLY, MessageState::Received).await;
    let Messages::Ok { messages, .. } = removed.core.messages(&removed_chat, None, None).await
    else {
        panic!("the removed installation retains its old history");
    };
    assert!(messages.iter().any(|message| message.text == LINKED));
    assert!(
        messages
            .iter()
            .all(|message| message.text != AFTER && message.text != REPLY)
    );
    cell.assert_never_logged(&[ANA, BEN, SIBLING, REMOVED, FIRST, LINKED, AFTER, REPLY]);
}
