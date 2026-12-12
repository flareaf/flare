//! Registration recovery across restart, pause and deletion (docs/guidelines/app.md F3, F5).

use std::sync::Arc;
use std::time::Duration;

use flare_core::notify::Drained;
use flare_core::outcome::{DeleteAccount, DeleteStep, MessageState};
use flare_core::push::{PushProvider, RegisterPush, UnregisterPush};
use tokio::sync::Notify;

use super::support::proxy::BlobFault;
use super::{Distributor, cell, connect, count_push, create_account, exact_target};
use super::{eventually, has_message, make_account, online, proxied, send, targets};

#[tokio::test]
async fn lost_put_and_delete_reconcile_after_restart() {
    let cell = cell().await;
    let wake = Distributor::start("/restart").await;
    let (proxy, device) = proxied(&cell).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    *proxy.lose.lock().unwrap() = Some("PUT /v1/devices/".into());
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Unreachable
    );
    assert!(exact_target(&cell, &wake.url));
    drop(core);
    let running = device.start();
    online(&running.core).await;
    assert_eq!(count_push(&proxy, "PUT "), 2);
    running.core.pause().await;
    drop(running);
    let (core, _) = device.open();
    *proxy.lose.lock().unwrap() = Some("DELETE /v1/devices/".into());
    assert_eq!(core.unregister_push().await, UnregisterPush::Unreachable);
    assert_eq!(targets(&cell), 0);
    drop(core);
    let running = device.start();
    online(&running.core).await;
    assert_eq!(count_push(&proxy, "DELETE "), 2);
    assert_eq!(
        count_push(&proxy, "PUT "),
        2,
        "lost DELETE must never re-register"
    );
}

#[tokio::test]
async fn retry_after_survives_reopen_and_native_target_rotation() {
    let cell = cell().await;
    let first = Distributor::start("/first").await;
    let second = Distributor::start("/second").await;
    let (proxy, device) = proxied(&cell).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    proxy.fault(
        "PUT /v1/devices/",
        BlobFault::Refuse {
            status: 429,
            code: "rate_limited",
            retry_after: Some(60),
            after_forward: false,
        },
    );
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, &first.url)
            .await,
        RegisterPush::RateLimited {
            retry_after: Some(60)
        }
    );
    drop(core);
    let running = device.start();
    online(&running.core).await;
    assert!(matches!(
        running
            .core
            .register_push(PushProvider::Unifiedpush, &second.url)
            .await,
        RegisterPush::RateLimited {
            retry_after: Some(1..=60)
        }
    ));
    assert_eq!(count_push(&proxy, "PUT "), 1);
    assert_eq!(targets(&cell), 0);
}

#[tokio::test]
async fn lost_delete_stops_account_deletion_before_the_signing_device() {
    let cell = cell().await;
    let wake = Distributor::start("/delete").await;
    let (proxy, device) = proxied(&cell).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Registered
    );
    *proxy.lose.lock().unwrap() = Some("DELETE /v1/devices/".into());
    assert_eq!(
        core.delete_account().await,
        DeleteAccount::Unreachable {
            step: DeleteStep::UnregisterPush
        }
    );
    assert_eq!(core.delete_account().await, DeleteAccount::Deleted);
    let seen = proxy.seen.lock().unwrap();
    let deletes: Vec<_> = seen
        .iter()
        .filter(|call| call.request.starts_with("DELETE /v1/devices/"))
        .collect();
    assert_eq!(deletes.len(), 3);
    assert!(deletes[0].lost);
    assert!(deletes[0].request.contains("/push "));
    assert!(deletes[1].request.contains("/push "));
    assert!(!deletes[2].request.contains("/push "));
}

#[tokio::test]
async fn deletion_waits_for_in_flight_registration_even_when_the_caller_cancels() {
    let cell = cell().await;
    let wake = Distributor::start("/racing").await;
    let (proxy, device) = proxied(&cell).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    proxy.fault(
        "PUT /v1/devices/",
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    let registering = tokio::spawn({
        let core = core.clone();
        async move {
            core.register_push(PushProvider::Unifiedpush, &wake.url)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), arrived.notified())
        .await
        .unwrap();
    registering.abort();
    let mut deleting = tokio::spawn(async move { core.delete_account().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut deleting)
            .await
            .is_err()
    );
    release.notify_one();
    assert_eq!(deleting.await.unwrap(), DeleteAccount::Deleted);
    assert_eq!(count_push(&proxy, "DELETE "), 1);
    assert_eq!(targets(&cell), 0);
}

#[tokio::test]
async fn pause_releases_the_writer_during_registration() {
    let cell = cell().await;
    let wake = Distributor::start("/pause").await;
    let (proxy, device) = proxied(&cell).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    proxy.fault(
        "PUT /v1/devices/",
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    let registering = tokio::spawn({
        let core = core.clone();
        async move {
            core.register_push(PushProvider::Unifiedpush, &wake.url)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), arrived.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), core.pause())
        .await
        .unwrap();
    assert!(matches!(
        core.drain_once(Duration::from_secs(2)).await,
        Drained::Ok { .. }
    ));
    release.notify_one();
    assert_eq!(registering.await.unwrap(), RegisterPush::Unreachable);
    assert_eq!(count_push(&proxy, "PUT "), 1);
}

#[tokio::test]
async fn unregister_stops_wakes_before_the_next_message() {
    let cell = cell().await;
    let wake = Distributor::start("/unregistered").await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (chat, received) = connect(&ana, &ben).await;
    assert_eq!(
        ben.core
            .register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Registered
    );
    assert_eq!(
        ben.core.unregister_push().await,
        UnregisterPush::Unregistered
    );
    ben.core.pause().await;
    send(&ana.core, &chat, "message without a wake").await;
    eventually("message is available without a wake", || async {
        match ben.core.drain_once(Duration::from_secs(2)).await {
            Drained::Ok { unread, .. } if unread > 0 => Some(()),
            _ => None,
        }
    })
    .await;
    ben.core.resume();
    has_message(
        &ben.core,
        &received,
        "message without a wake",
        MessageState::Received,
    )
    .await;
    assert_eq!(wake.posts(), 0);
}

#[tokio::test]
async fn busy_target_is_retried_on_the_next_connect() {
    let cell = cell().await;
    let wake = Distributor::start("/busy").await;
    let (proxy, device) = proxied(&cell).await;
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    proxy.fault(
        "PUT /v1/devices/",
        BlobFault::Refuse {
            status: 503,
            code: "push_target_unavailable",
            retry_after: None,
            after_forward: false,
        },
    );
    assert_eq!(
        core.register_push(PushProvider::Unifiedpush, &wake.url)
            .await,
        RegisterPush::Pending,
    );
    assert_eq!(targets(&cell), 0);
    drop(core);
    let running = device.start();
    online(&running.core).await;
    assert!(exact_target(&cell, &wake.url));
    assert_eq!(count_push(&proxy, "PUT "), 2);
}
