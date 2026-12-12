//! Expired history for a device that left the own group while quiet
//! (ARCHITECTURE.md D5, D12, §8; docs/guidelines/delivery.md D13).

use std::sync::Arc;
use std::time::Duration;

use flare_core::TestClock;
use flare_core::outcome::{Devices, HistoryState, RelinkDevice};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::support::devices::link_install;
use super::support::people::create_account;
use super::support::proxy::{BlobFault, Proxy};
use super::support::{Cell, Device, eventually};
use super::{DAY, LAPTOP, outgoing, send_now, settled, this_device};

const FETCH: &str = "GET /v1/blobs/";

#[tokio::test]
async fn a_quiet_device_can_replace_its_expired_history_after_linking_back() {
    let cell = Cell::start_with(&[("FLARE_BLOB_MIN_FREE_BYTES", "1")]).await;
    let clock = TestClock::new();
    let phone = Device::new(&cell.addr).with_clock(clock.clone());
    let proxy = Proxy::start_streaming_mailbox(cell.port).await;
    let mut laptop_install = Device::new(&cell.addr).with_clock(clock.clone());
    laptop_install.addr.base.clone_from(&proxy.base);
    let phone = phone.start();
    create_account(&phone.core, "Ana").await;
    link_install(&laptop_install, &phone, LAPTOP).await;
    let laptop = laptop_install.start();
    let target = this_device(&laptop.core).await;
    outgoing(&phone.core, LAPTOP, &target).await;

    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    proxy.fault(
        FETCH,
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    send_now(&phone.core, &target).await;
    timeout(Duration::from_secs(5), arrived.notified())
        .await
        .unwrap();
    assert_eq!(laptop.core.history_state().await, HistoryState::Importing);
    settled(&phone.core, &target).await;
    laptop.stop().await;
    release.notify_one();

    clock.advance(Duration::from_secs(31 * DAY));
    eventually(
        "the target leaves the own group but remains registered",
        || async {
            match phone.core.devices().await {
                Devices::Ok { devices } => devices
                    .into_iter()
                    .find(|device| device.device_id == target && device.quiet),
                _ => None,
            }
        },
    )
    .await;
    eventually(
        "Link back restores the same subject before requesting a replacement",
        || async {
            (phone.core.relink_device(&target).await == RelinkDevice::Linked).then_some(())
        },
    )
    .await;
    proxy.fault(
        FETCH,
        BlobFault::Refuse {
            status: 410,
            code: "blob_gone",
            retry_after: None,
            after_forward: false,
        },
    );
    let laptop = laptop_install.start();
    eventually(
        "the readmitted device imports a replacement archive",
        || async { (laptop.core.history_state().await == HistoryState::None).then_some(()) },
    )
    .await;
    let fetches = proxy.seen.lock().unwrap();
    let expired = fetches
        .iter()
        .find(|one| one.request.starts_with(FETCH) && one.status.contains(" 410 "))
        .unwrap();
    let latest = fetches
        .iter()
        .find(|one| one.request.starts_with(FETCH) && one.status.contains(" 200 ") && !one.lost)
        .unwrap();
    assert_ne!(expired.request, latest.request);
}
