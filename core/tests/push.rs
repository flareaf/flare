//! Signed registrations, retries and wakes on a disposable loopback cell
//! (docs/guidelines/push.md P1–P6; docs/guidelines/app.md F3, F5).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/push_recovery.rs"]
mod recovery;
mod support;
#[path = "support/wake.rs"]
mod wake;

use std::time::Duration;

use flare_core::notify::Drained;
use flare_core::outcome::{ConnectionState, CreateKeys, MessageState, Publish};
use flare_core::push::{PushProvider, RegisterPush, UnregisterPush};
use support::people::{connect, create_account, has_message, make_account, send};
use support::proxy::Proxy;
use support::{Cell, Device, eventually};
use wake::Distributor;

async fn cell() -> Cell {
    Cell::start_with(&[("FLARE_PUSH_INSECURE_TARGETS", "1")]).await
}

async fn proxied(cell: &Cell) -> (Proxy, Device) {
    let proxy = Proxy::start_streaming_mailbox(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    (proxy, Device::new(&addr))
}

fn targets(cell: &Cell) -> i64 {
    rusqlite::Connection::open_with_flags(
        cell.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row("SELECT count(*) FROM push_targets", [], |row| row.get(0))
    .unwrap()
}

fn exact_target(cell: &Cell, target: &str) -> bool {
    rusqlite::Connection::open_with_flags(
        cell.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row(
        "SELECT EXISTS (SELECT 1 FROM push_targets WHERE provider = 'unifiedpush' AND target = ?1)",
        [target],
        |row| row.get(0),
    )
    .unwrap()
}

fn count_push(proxy: &Proxy, method: &str) -> usize {
    proxy
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| {
            seen.request.starts_with(method) && seen.request.contains("/push ") && seen.signed
        })
        .count()
}

async fn online(core: &flare_core::Core) {
    eventually("followed stream open", || async {
        (core.connection().state == ConnectionState::Online).then_some(())
    })
    .await;
}

#[tokio::test]
async fn paused_device_wakes_and_drains() {
    let cell = cell().await;
    let wake = Distributor::start("/wake").await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (chat, received) = connect(&ana, &ben).await;
    assert_eq!(
        ben.core
            .register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Registered
    );
    ben.core.pause().await;
    send(&ana.core, &chat, "hi").await;
    eventually("a loopback wake", || async {
        (wake.posts() == 1).then_some(())
    })
    .await;
    assert!(matches!(
        ben.core.drain_once(Duration::from_secs(10)).await,
        Drained::Ok { complete: true, .. }
    ));
    ben.core.resume();
    has_message(&ben.core, &received, "hi", MessageState::Received).await;
}

#[tokio::test]
async fn followed_stream_does_not_wake() {
    let cell = cell().await;
    let wake = Distributor::start("/followed").await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (chat, received) = connect(&ana, &ben).await;
    assert_eq!(
        ben.core
            .register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Registered
    );
    online(&ben.core).await;
    send(&ana.core, &chat, "hi").await;
    has_message(&ben.core, &received, "hi", MessageState::Received).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(wake.posts(), 0);
}

#[tokio::test]
async fn same_target_is_sent_each_time_and_unregister_is_idempotent() {
    let cell = cell().await;
    let wake = Distributor::start("/same").await;
    let (proxy, device) = proxied(&cell).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    for _ in 0..2 {
        assert_eq!(
            core.register_push(PushProvider::Unifiedpush, &wake.url)
                .await,
            RegisterPush::Registered
        );
    }
    assert_eq!(count_push(&proxy, "PUT "), 2);
    assert!(exact_target(&cell, &wake.url));
    for _ in 0..2 {
        assert_eq!(core.unregister_push().await, UnregisterPush::Unregistered);
    }
    assert_eq!(count_push(&proxy, "DELETE "), 1);
    assert_eq!(targets(&cell), 0);
}

#[tokio::test]
async fn provider_dead_target_is_registered_again_on_native_handover() {
    let cell = cell().await;
    let wake = Distributor::start("/gone").await;
    wake.answer(404);
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (chat, _) = connect(&ana, &ben).await;
    assert_eq!(
        ben.core
            .register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Registered
    );
    ben.core.pause().await;
    send(&ana.core, &chat, "hi").await;
    eventually("dead target removed by the cell", || async {
        (targets(&cell) == 0).then_some(())
    })
    .await;
    assert_eq!(wake.posts(), 1);
    wake.answer(200);
    ben.core.resume();
    assert_eq!(
        ben.core
            .register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Registered
    );
    assert!(exact_target(&cell, &wake.url));
    ben.core.pause().await;
    send(&ana.core, &chat, "again").await;
    eventually("replacement target is woken", || async {
        (wake.posts() == 2).then_some(())
    })
    .await;
}

#[tokio::test]
async fn native_target_received_before_publish_survives_restart() {
    let cell = cell().await;
    let wake = Distributor::start("/early").await;
    let device = Device::new(&cell.addr);
    let (core, _) = device.open();
    assert_eq!(core.create_keys("Ana").await, CreateKeys::Created);
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Pending
    );
    drop(core);
    let running = device.start();
    assert!(matches!(
        running.core.publish().await,
        Publish::Ready { .. }
    ));
    eventually("published device registered its saved target", || async {
        exact_target(&cell, &wake.url).then_some(())
    })
    .await;
}

#[tokio::test]
async fn cell_refusals_are_typed_without_touching_external_providers() {
    let strict = Cell::start().await;
    let (proxy, device) = proxied(&strict).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    assert_eq!(
        core.register_push(PushProvider::Apns, "00ff").await,
        RegisterPush::NotSetUp
    );
    assert_eq!(
        core.register_push(PushProvider::Fcm, &"a".repeat(4096))
            .await,
        RegisterPush::NotSetUp
    );
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, "https://127.0.0.1:6443/up")
            .await,
        RegisterPush::Invalid
    );
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, "https://127.0.0.1:6443/up")
            .await,
        RegisterPush::Invalid
    );
    assert_eq!(count_push(&proxy, "PUT "), 4);
    drop(core);
    let running = device.start();
    online(&running.core).await;
    assert_eq!(
        count_push(&proxy, "PUT "),
        4,
        "discarded target is not retried"
    );

    let local = cell().await;
    let device = Device::new(&local.addr);
    let (core, _) = device.open();
    create_account(&core, "Ben").await;
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, "http://127.0.0.1:80/up")
            .await,
        RegisterPush::Invalid
    );
    assert_eq!(targets(&local), 0);
}
