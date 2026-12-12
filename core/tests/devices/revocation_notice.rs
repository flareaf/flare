//! Device-list invalidation when the final Remove is a regular chat commit
//! (ARCHITECTURE.md §4, §8; docs/guidelines/app.md F6).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use flare_core::outcome::{Event, RemoveDevice, UpdateKeys};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::{devices, joined_roster, roster, store, subject, this_device_id};
use crate::support::devices::link_install;
use crate::support::people::{connect, create_account};
use crate::support::proxy::{BlobFault, Proxy};
use crate::support::{Cell, Device, eventually};

#[tokio::test]
async fn an_ordinary_ordered_echo_notifies_the_device_list_when_removal_finishes() {
    let cell = Cell::start().await;
    let mut phone = Device::new(&cell.addr);
    let peer = Device::new(&cell.addr);
    let laptop = Device::new(&cell.addr);
    let ana = phone.start();
    let ben = peer.start();
    create_account(&ana.core, "Notice Ana").await;
    create_account(&ben.core, "Notice Ben").await;
    let (direct, peer_direct) = connect(&ana, &ben).await;
    link_install(&laptop, &ana, "Notice Laptop").await;
    let linked = laptop.start();
    let target = this_device_id(&linked.core).await;
    let phone_key = subject(&phone);
    let laptop_key = subject(&laptop);
    let peer_key = subject(&peer);
    let before = BTreeSet::from([phone_key, laptop_key, peer_key]);
    let baseline = joined_roster(&phone, Some(&direct), &before).await;
    joined_roster(&peer, Some(&peer_direct), &before).await;
    joined_roster(&phone, None, &BTreeSet::from([phone_key, laptop_key])).await;
    let delivery: String = store(&phone)
        .query_row(
            "SELECT group_id FROM chats WHERE id = ?1",
            [&direct],
            |row| row.get(0),
        )
        .unwrap();
    ana.stop().await;
    drop(linked);

    let proxy = Proxy::start_streaming_mailbox(cell.port).await;
    phone.addr.base.clone_from(&proxy.base);
    let final_path = format!("POST /v1/groups/{delivery}/commits ");
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    proxy.fault(
        &final_path,
        BlobFault::Refuse {
            status: 429,
            code: "rate_limit",
            retry_after: Some(1),
            after_forward: false,
        },
    );
    // A deferred ordinary removal must not block the own-group removal.
    // The next submission is held before reaching the cell.
    proxy.fault(
        &final_path,
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    let ana = phone.start();
    assert_eq!(
        ana.core.remove_device(&target).await,
        RemoveDevice::Removing
    );
    joined_roster(&phone, None, &BTreeSet::from([phone_key])).await;
    timeout(Duration::from_secs(8), arrived.notified())
        .await
        .expect("the deferred ordinary removal reaches the proxy");
    let sealed: Vec<u8> = store(&phone)
        .query_row(
            "SELECT body FROM outbox WHERE chat_id = ?1 AND kind = 'commit' AND NOT failed",
            [&direct],
            |row| row.get(0),
        )
        .unwrap();
    let body: Value = serde_json::from_slice(&sealed).unwrap();
    assert_eq!(body["epoch"], baseline.epoch);
    assert_eq!(
        body["removed"],
        serde_json::json!([baseline.refs[&laptop_key]])
    );
    assert_eq!(roster(&phone, Some(&direct)).as_ref(), Some(&baseline));
    assert!(
        devices(&ana.core)
            .await
            .iter()
            .any(|device| device.device_id == target && device.removing)
    );

    // Stop the sender before the cell accepts the held request. Its fresh
    // event queue will see settlement, not the initial revocation notices.
    ana.stop().await;
    release.notify_one();
    let survivors = BTreeSet::from([phone_key, peer_key]);
    let removed = joined_roster(&peer, Some(&peer_direct), &survivors).await;
    let mut expected_refs = baseline.refs.clone();
    expected_refs.remove(&laptop_key);
    assert_eq!(removed.refs, expected_refs);
    assert_eq!(removed.epoch, baseline.epoch + 1);
    assert_eq!(roster(&phone, Some(&direct)).as_ref(), Some(&baseline));
    // Advance past the old delivery token at the real cell. A successful
    // retry cannot settle the removal in place of its ordered mailbox echo.
    assert_eq!(ben.core.update_keys(&peer_direct).await, UpdateKeys::Queued);
    eventually("the peer advances beyond the removal epoch", || async {
        roster(&peer, Some(&peer_direct)).filter(|current| current.epoch > removed.epoch)
    })
    .await;

    let ana = phone.start();
    let settled = joined_roster(&phone, Some(&direct), &survivors).await;
    assert!(settled.epoch >= removed.epoch);
    assert_eq!(settled.refs, expected_refs);
    eventually(
        "the final ordinary settlement invalidates the device list",
        || async {
            ana.events
                .lock()
                .unwrap()
                .contains(&Event::DevicesChanged)
                .then_some(())
        },
    )
    .await;
    assert!(
        devices(&ana.core)
            .await
            .iter()
            .all(|device| device.device_id != target)
    );
    let seen = proxy.seen.lock().unwrap();
    assert!(seen.iter().any(|request| {
        request.request.starts_with(&final_path) && request.status.contains(" 200 ") && request.lost
    }));
    assert!(seen.iter().all(|request| {
        !request.request.starts_with(&final_path)
            || !request.status.contains(" 200 ")
            || request.lost
    }));
}
