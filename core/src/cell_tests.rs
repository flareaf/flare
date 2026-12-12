//! The live link-preview check against a local erasure that has paused
//! work but not yet dropped the session (docs/guidelines/release.md R9),
//! and the attachment limit a cell advertises (delivery.md D11).

use std::sync::Arc;

use tokio::sync::Notify;

use super::{MAX_SEALED, PRIVATE_LINK_PREVIEWS, sealed_len};
use crate::support::people::create_account;
use crate::support::proxy::{BlobFault, Proxy};
use crate::support::{Cell, Device};

#[tokio::test]
async fn an_answer_during_a_paused_erasure_authorizes_nothing() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let proxy = Proxy::start(cell.port).await;
    let mut device = Device::new(&cell.addr);
    device.addr.base.clone_from(&proxy.base);
    let (core, _) = device.open();
    create_account(&core, "Ana").await;
    assert_eq!(core.link_previews_fresh().await, PRIVATE_LINK_PREVIEWS);

    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    proxy.fault(
        "GET /v1/cell ",
        BlobFault::Hold {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    let check = tokio::spawn({
        let core = core.clone();
        async move { core.link_previews_fresh().await }
    });
    if PRIVATE_LINK_PREVIEWS {
        arrived.notified().await;
    }
    // As erasure does first: local work paused, the session still loaded.
    let pause = core.inner.erasure.pause();
    release.notify_one();
    assert!(!check.await.unwrap_or(true));
    assert!(core.inner.session.lock().await.is_some());
    assert!(!core.inner.erasure.pending());

    drop(pause);
    assert_eq!(core.link_previews_fresh().await, PRIVATE_LINK_PREVIEWS);
}

#[tokio::test]
async fn the_attachment_limit_is_the_smaller_of_cell_and_core() {
    use crate::outcome::ServerInfo;

    let known = |media, max_attachment_bytes| ServerInfo::Known {
        server: "flare.test".into(),
        cell: "eu1.flare.test".into(),
        media,
        calls: false,
        agents: true,
        link_previews: false,
        max_attachment_bytes,
    };
    // An older cell says nothing: core's own bound.
    assert_eq!(
        super::attachment_limit(&known(true, None)),
        Some(MAX_SEALED)
    );
    // A cell may not raise core's bound.
    assert_eq!(
        super::attachment_limit(&known(true, Some(2 * MAX_SEALED))),
        Some(MAX_SEALED)
    );
    assert_eq!(super::attachment_limit(&known(false, Some(1 << 20))), None);

    let lower =
        Cell::start_with(&[("FLARE_MEDIA", "on"), ("FLARE_MAX_BLOB_BYTES", "2000000")]).await;
    let (core, _) = Device::new(&lower.addr).open();
    assert_eq!(core.attachment_limit().await, Some(2_000_000));
    // The largest plain size fits; one byte more does not.
    let fits = super::largest_plain(2_000_000);
    assert!(sealed_len(fits) <= 2_000_000 && sealed_len(fits + 1) > 2_000_000);
    assert!(sealed_len(super::largest_plain(MAX_SEALED)) <= MAX_SEALED);
    let off = Cell::start_with(&[("FLARE_MAX_BLOB_BYTES", "2000000")]).await;
    let (core, _) = Device::new(&off.addr).open();
    assert_eq!(core.attachment_limit().await, None);
}
