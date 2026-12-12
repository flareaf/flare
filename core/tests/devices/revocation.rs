//! Credential revocation and exact MLS removal across a real restart
//! (ARCHITECTURE.md §4, §8; docs/guidelines/envelopes.md E2, E4).

use std::collections::BTreeSet;

use flare_core::Core;
use flare_core::outcome::{
    AccountState, ChatState, ConnectionState, Contacts, CreateGroup, DeviceSummary, Devices,
    EraseDevice, MessageState, Messages, RemoveDevice,
};
use flare_core::secrets::SecretStore;

use super::roster::{Roster, roster, store, subject};
use crate::support::devices::link_install;
use crate::support::people::{chat_named, connect, create_account, has_message, send};
use crate::support::proxy::{BlobFault, Proxy};
use crate::support::{Cell, Device, eventually};

#[cfg(feature = "test-clock")]
#[path = "direct_departure.rs"]
mod direct_departure;
#[path = "revocation_notice.rs"]
mod revocation_notice;

async fn devices(core: &Core) -> Vec<DeviceSummary> {
    match core.devices().await {
        Devices::Ok { devices } => devices,
        other => panic!("could not list registered devices: {other:?}"),
    }
}

async fn this_device_id(core: &Core) -> String {
    devices(core)
        .await
        .into_iter()
        .find(|device| device.this_device)
        .expect("this install in its signed device list")
        .device_id
}

async fn chat_id(core: &Core, name: &str) -> String {
    eventually(&format!("the install joins {name}"), || {
        chat_named(core, name)
    })
    .await
    .id
}

async fn group_with_peer(core: &Core, name: &str, peer: &str) {
    let contact = eventually("the peer is reachable for a group invitation", || async {
        match core.contacts().await {
            Contacts::Ok { contacts } => contacts
                .into_iter()
                .find(|c| c.name.as_deref() == Some(peer) && c.reachable),
            _ => None,
        }
    })
    .await;
    let outcome = core.create_group(name, &[contact.id], false).await;
    assert!(
        matches!(outcome, CreateGroup::Started { .. }),
        "{outcome:?}"
    );
}

async fn joined_roster(
    device: &Device,
    chat: Option<&str>,
    expected: &BTreeSet<[u8; 32]>,
) -> Roster {
    eventually(
        "all and only the fixture devices have authenticated leaves",
        || async { roster(device, chat).filter(|current| current.refs.keys().eq(expected.iter())) },
    )
    .await
}

const DELETE: &str = "DELETE /v1/devices/";

async fn lose_delete_reply(cell: &Cell, approver: &mut Device, target: &str, key: &[u8; 32]) {
    let proxy = Proxy::start(cell.port).await;
    approver.addr.base.clone_from(&proxy.base);
    proxy.fault(
        DELETE,
        BlobFault::Refuse {
            status: 503,
            code: "busy",
            retry_after: None,
            after_forward: true,
        },
    );
    // Don't let this process confirm the ambiguity even if it tries a list
    // immediately. The other install can still read the real cell's roster.
    proxy.fault(
        "GET /v1/devices ",
        BlobFault::Refuse {
            status: 503,
            code: "busy",
            retry_after: None,
            after_forward: false,
        },
    );
    let (before_restart, _) = approver.open();
    assert_ne!(
        before_restart.remove_device(target).await,
        RemoveDevice::Removed
    );
    {
        let requests = proxy.seen.lock().unwrap();
        let path = format!("{DELETE}{target} ");
        assert!(requests.iter().any(|seen| {
            seen.request.starts_with(&path) && seen.signed && seen.status.contains(" 503 ")
        }));
    }
    let (persisted_key, access_revoked): (Vec<u8>, bool) = store(approver)
        .query_row(
            "SELECT leaf_key, access_revoked FROM pending_device_removals WHERE device_id = ?1",
            [target],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the exact target was journaled before the unconfirmed DELETE");
    assert_eq!(persisted_key.as_slice(), key);
    assert!(
        !access_revoked,
        "the approver cannot yet confirm cell revocation"
    );
    drop(before_restart);
    approver.addr.base.clone_from(&cell.addr.base);
    let (reopened, _) = approver.open();
    assert!(
        devices(&reopened)
            .await
            .iter()
            .any(|device| device.device_id == target && device.removing),
        "the revoked but unsettled device remains visible after restart"
    );
}

#[tokio::test]
async fn a_removed_device_leaves_every_group() {
    let cell = Cell::start().await;
    let mut approver = Device::new(&cell.addr);
    let ana = approver.start();
    create_account(&ana.core, "Revocation Ana").await;
    let peer = Device::new(&cell.addr);
    let ben = peer.start();
    create_account(&ben.core, "Revocation Ben").await;
    let (_, ben_direct) = connect(&ana, &ben).await;
    group_with_peer(&ana.core, "Revocation Hike", "Revocation Ben").await;
    let ben_group = chat_id(&ben.core, "Revocation Hike").await;

    let survivor = Device::new(&cell.addr);
    link_install(&survivor, &ana, "Revocation Tablet").await;
    let tablet = survivor.start();
    let removed = Device::new(&cell.addr);
    link_install(&removed, &ana, "Revocation Laptop").await;
    let laptop = removed.start();
    let approver_id = this_device_id(&ana.core).await;
    let survivor_id = this_device_id(&tablet.core).await;
    let target_id = this_device_id(&laptop.core).await;
    let target_key = subject(&removed);
    let own_keys = BTreeSet::from([subject(&approver), subject(&survivor), target_key]);
    let mut chat_keys = own_keys.clone();
    assert!(chat_keys.insert(subject(&peer)));
    assert_eq!(
        own_keys.len(),
        3,
        "each of Ana's installs has a distinct signing key"
    );
    let groups = [
        (&survivor, None, &own_keys),
        (&peer, Some(ben_direct.as_str()), &chat_keys),
        (&peer, Some(ben_group.as_str()), &chat_keys),
    ];
    let mut before = Vec::new();
    for (device, id, keys) in groups {
        before.push(joined_roster(device, id, keys).await);
    }

    // Give the revoked install history it must be able to read after losing access.
    let exchanges = [
        (
            &ben_direct,
            "Revocation Ben",
            "Before revocation in the direct chat",
        ),
        (
            &ben_group,
            "Revocation Hike",
            "Before revocation in the group chat",
        ),
    ];
    let mut laptop_cache = Vec::new();
    for (ben_id, name, text) in exchanges {
        let id = chat_id(&laptop.core, name).await;
        send(&ben.core, ben_id, text).await;
        has_message(&laptop.core, &id, text, MessageState::Received).await;
        laptop_cache.push((id, text));
    }
    let AccountState::Ready { me } = laptop.core.account().await else {
        panic!("the laptop was signed in before revocation");
    };
    laptop.stop().await;
    ana.stop().await;

    lose_delete_reply(&cell, &mut approver, &target_id, &target_key).await;
    let survivor_ids = BTreeSet::from([approver_id, survivor_id]);
    let listed = |devices: Vec<DeviceSummary>| {
        devices
            .into_iter()
            .map(|device| device.device_id)
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(listed(devices(&tablet.core).await), survivor_ids);
    for ((device, id, _), snapshot) in groups.into_iter().zip(&before) {
        assert_eq!(
            roster(device, id).as_ref(),
            Some(snapshot),
            "DELETE alone does not change MLS"
        );
    }
    // Reopen the same encrypted install. Do not issue another user removal:
    // reconciliation must resume the old intent even though the id now lists absent.
    let restarted = approver.start();
    for ((device, id, _), mut snapshot) in groups.into_iter().zip(before) {
        assert!(snapshot.refs.remove(&target_key).is_some());
        eventually(
            "an ordered commit removes only the selected leaf and reference",
            || async {
                roster(device, id).filter(|current| {
                    current.epoch > snapshot.epoch && current.refs == snapshot.refs
                })
            },
        )
        .await;
    }

    eventually(
        "the restarted approver reports removal complete",
        || async {
            match restarted.core.remove_device(&target_id).await {
                RemoveDevice::Removed => Some(()),
                RemoveDevice::Removing => None,
                other => panic!("a verified removal did not settle: {other:?}"),
            }
        },
    )
    .await;

    let laptop = removed.start();
    let lost = AccountState::DeviceAccessLost { me };
    eventually(
        "the revoked install reports loss of device access",
        || async { (laptop.core.account().await == lost).then_some(()) },
    )
    .await;
    for (id, text) in &laptop_cache {
        let Messages::Ok { chat, messages, .. } = laptop.core.messages(id, None, None).await else {
            panic!("cached history remains readable after access loss");
        };
        assert_eq!(
            chat.state,
            ChatState::Active,
            "access loss is not MLS removal"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.text == *text && message.state == MessageState::Received)
        );
    }
    laptop.stop().await;
    let (erasing, _) = removed.open();
    assert_eq!(
        erasing.account().await,
        lost,
        "access loss survives a restart"
    );
    assert_eq!(erasing.erase_device().await, EraseDevice::Done);
    assert_eq!(erasing.account().await, AccountState::None);
    assert!(removed.secrets.get("account").unwrap().is_none());
    for file in ["flare.db", "flare.db-wal", "flare.db-shm"] {
        assert!(!removed.dir.path().join(file).exists(), "erase left {file}");
    }
    assert_eq!(listed(devices(&tablet.core).await), survivor_ids);

    for (ben_id, name, _) in exchanges {
        let tablet_id = chat_id(&tablet.core, name).await;
        send(&ben.core, ben_id, "After revocation, from Ben").await;
        has_message(
            &tablet.core,
            &tablet_id,
            "After revocation, from Ben",
            MessageState::Received,
        )
        .await;
        send(
            &tablet.core,
            &tablet_id,
            "After revocation, from the tablet",
        )
        .await;
        has_message(
            &ben.core,
            ben_id,
            "After revocation, from the tablet",
            MessageState::Received,
        )
        .await;
    }
}

#[tokio::test]
async fn this_device_cannot_remove_itself() {
    let cell = Cell::start().await;
    let install = Device::new(&cell.addr);
    let (core, _) = install.open();
    create_account(&core, "Removal Refusals").await;
    let own_id = this_device_id(&core).await;
    assert_eq!(core.remove_device(&own_id).await, RemoveDevice::ThisDevice);
    let unknown = format!("aaaaaaaaaaaaaaaaaaaaaaaaae@{}", cell.addr.host);
    assert_eq!(core.remove_device(&unknown).await, RemoveDevice::NotFound);
    assert_eq!(this_device_id(&core).await, own_id);
}

#[tokio::test]
async fn the_linked_device_names_its_approver() {
    let cell = Cell::start().await;
    let home = Device::new(&cell.addr);
    let home = home.start();
    create_account(&home.core, "Approver Names").await;
    let phone = Device::new(&cell.addr);
    link_install(&phone, &home, "Phone").await;
    let phone = phone.start();
    let phone_id = this_device_id(&phone.core).await;
    let laptop = Device::new(&cell.addr);
    link_install(&laptop, &phone, "Laptop").await;
    let (laptop, _) = laptop.open();
    let approver = devices(&laptop)
        .await
        .into_iter()
        .find(|device| device.device_id == phone_id)
        .expect("the linked install lists its approving device");
    assert_eq!(approver.name.as_deref(), Some("Phone"));
    assert!(!approver.this_device);
}

#[tokio::test]
async fn erasing_a_live_profile_cancels_its_mailbox_before_the_next_account() {
    let cell = Cell::start().await;
    let install = Device::new(&cell.addr);
    let running = install.start();
    create_account(&running.core, "Old account").await;
    let old_id = this_device_id(&running.core).await;
    eventually("the old mailbox is following", || async {
        (running.core.connection().state == ConnectionState::Online).then_some(())
    })
    .await;
    assert_eq!(running.core.erase_device().await, EraseDevice::Done);
    create_account(&running.core, "New account").await;
    assert_ne!(this_device_id(&running.core).await, old_id);

    let peer = Device::new(&cell.addr);
    let peer = peer.start();
    create_account(&peer.core, "Ben").await;
    let (new_chat, peer_chat) = connect(&running, &peer).await;
    send(&peer.core, &peer_chat, "To the new mailbox").await;
    has_message(
        &running.core,
        &new_chat,
        "To the new mailbox",
        MessageState::Received,
    )
    .await;
}
