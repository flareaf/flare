//! Native send and account teardown cancel origin work independently of
//! webview cancellation (docs/guidelines/release.md R9; envelopes.md E11; app.md F3).

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use flare_core::outcome::{
    AccountState, CommitDraft, DeleteAccount, Devices, EraseDevice, RemoveDevice,
};
use flare_core::previews::{BoxFuture, GeneratePreview, Io, Network, PreparePreview};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use super::support::Cell;
use super::support::people::connect;
use super::{PAGE, Recording, prepare, previews_on, store};

/// An origin that has received GET but never finishes the response body.
/// Native revocation must close it rather than wait for the fetch timeout.
struct BodyHeld {
    reading: Arc<Notify>,
    closed: Arc<Notify>,
}
impl Network for BodyHeld {
    fn resolve<'a>(&'a self, _: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async { Ok(vec!["93.184.215.14".parse().expect("public")]) })
    }
    fn connect<'a>(&'a self, _: SocketAddr, _: &'a str) -> BoxFuture<'a, io::Result<Box<dyn Io>>> {
        Box::pin(async move {
            let (client, mut site) = tokio::io::duplex(4096);
            let reading = Arc::clone(&self.reading);
            let closed = Arc::clone(&self.closed);
            tokio::spawn(async move {
                let mut request = [0; 1024];
                let _ = site.read(&mut request).await;
                site.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 1000\r\n\r\n<head><title>pending")
                    .await.expect("origin starts body");
                reading.notify_one();
                assert_eq!(site.read(&mut request).await.expect("origin closes"), 0);
                closed.notify_one();
            });
            Ok(Box::new(client) as Box<dyn Io>)
        })
    }
}

enum Revocation {
    Erase,
    Delete,
    Access,
}

async fn teardown(mode: Revocation) {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let sibling = if matches!(mode, Revocation::Access) {
        Some(super::support::devices::link_device(&cell, &alice, "Tablet").await)
    } else {
        None
    };
    let Devices::Ok { devices } = alice.core.devices().await else {
        panic!("devices")
    };
    let device_id = devices
        .into_iter()
        .find(|device| device.this_device)
        .expect("own device")
        .device_id;
    let bob = previews_on(&cell, "Bob").await;
    let (chat, _) = connect(&alice, &bob).await;
    let text = format!("Read {PAGE}");
    let revision = store(&alice.core, &chat, 0, &text).await;
    let request = prepare(&alice.core, &chat, revision, &text, 0).await;
    let reading = Arc::new(Notify::new());
    let closed = Arc::new(Notify::new());
    let network = BodyHeld {
        reading: Arc::clone(&reading),
        closed: Arc::clone(&closed),
    };
    let core = alice.core.clone();
    let pending = tokio::spawn(async move {
        core.generate_link_preview(&request, &network, |_| async { true })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), reading.notified())
        .await
        .expect("body starts");
    match mode {
        Revocation::Delete => assert_eq!(alice.core.delete_account().await, DeleteAccount::Deleted),
        Revocation::Erase => assert_eq!(alice.core.erase_device().await, EraseDevice::Done),
        Revocation::Access => {
            let tablet = sibling.as_ref().expect("sibling");
            assert!(matches!(
                tablet.core.remove_device(&device_id).await,
                RemoveDevice::Removed | RemoveDevice::Removing
            ));
            super::support::eventually("access loss independently verified", || async {
                matches!(
                    alice.core.account().await,
                    AccountState::DeviceAccessLost { .. }
                )
                .then_some(())
            })
            .await;
            assert!(!matches!(
                alice
                    .core
                    .prepare_link_preview(&chat, &text, None, revision, 0)
                    .await,
                PreparePreview::Ok { .. }
            ));
        }
    }
    let answer = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .expect("native teardown wakes fetch")
        .expect("fetch task");
    assert_eq!(answer, GeneratePreview::Expired);
    tokio::time::timeout(Duration::from_secs(1), closed.notified())
        .await
        .expect("origin connection closed");
}

#[tokio::test]
async fn erasing_the_device_closes_an_in_flight_body() {
    teardown(Revocation::Erase).await;
}

#[tokio::test]
async fn deleting_the_account_closes_an_in_flight_body() {
    teardown(Revocation::Delete).await;
}

#[tokio::test]
async fn verified_access_loss_closes_an_in_flight_body() {
    teardown(Revocation::Access).await;
}

#[tokio::test]
async fn plain_send_cancels_a_connection_without_a_webview_cancel() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (chat, _) = connect(&alice, &bob).await;
    let text = format!("Read {PAGE}");
    let revision = store(&alice.core, &chat, 0, &text).await;
    let request = prepare(&alice.core, &chat, revision, &text, 0).await;
    let release = Arc::new(Notify::new());
    let network = Recording::held(Arc::clone(&release));
    let pending_network = Arc::clone(&network);
    let core = alice.core.clone();
    let pending = tokio::spawn(async move {
        core.generate_link_preview(&request, pending_network.as_ref(), |_| async { true })
            .await
    });
    super::support::eventually("connection pending", || async {
        (network.counts().0 == 1).then_some(())
    })
    .await;
    assert!(matches!(
        alice.core.commit_chat_draft(&chat, revision).await,
        CommitDraft::Queued { .. }
    ));
    release.notify_one();
    assert_eq!(pending.await.expect("fetch task"), GeneratePreview::Expired);
    assert_eq!(network.counts().1, 0);
}
