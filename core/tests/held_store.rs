//! A store another process holds (the notification extension's drain) is
//! retried in seconds, not read as no account (docs/app-push.md "One writer";
//! docs/guidelines/delivery.md D2).

#![allow(clippy::unwrap_used)]

mod support;

use std::time::Duration;

use flare_core::ExclusiveWriter;
use flare_core::outcome::ConnectionState;
use support::people::create_account;
use support::{Cell, Device};

#[tokio::test(flavor = "multi_thread")]
async fn the_mailbox_connects_soon_after_another_holder_releases_the_store() {
    let cell = Cell::start().await;
    let ana = Device::new(&cell.addr);
    let running = ana.start();
    create_account(&running.core, "Ana").await;
    running.stop().await;

    let held = ExclusiveWriter::acquire(ana.dir.path()).await.unwrap();
    let running = ana.start();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_ne!(running.core.connection().state, ConnectionState::Online);
    drop(held);

    let online = tokio::time::timeout(Duration::from_secs(3), async {
        while running.core.connection().state != ConnectionState::Online {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        online.is_ok(),
        "the mailbox stayed offline after the release"
    );
}
