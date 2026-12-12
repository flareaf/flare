//! Retry history downloads and an expired pointer's receipt against a real
//! cell (ARCHITECTURE.md D12; docs/guidelines/delivery.md D12–D17).

use std::sync::Arc;
use std::time::Duration;

use flare_core::outcome::HistoryState;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::mailbox::{group_ids, own_outbox_idle};
use super::support::devices::link_install;
use super::support::proxy::{BlobFault, Proxy};
use super::support::{Device, Running, eventually};
use super::{
    BEFORE, Conversation, LAPTOP, chat, imported, outgoing, page, send_now, texts, this_device,
};

const DOWNLOAD: &str = "GET /v1/blobs/";

async fn linked_through_proxy(fixture: &Conversation, proxy: &Proxy) -> (Device, Running, String) {
    let mut install = fixture.install();
    install.addr.base.clone_from(&proxy.base);
    link_install(&install, &fixture.phone, LAPTOP).await;
    let laptop = install.start();
    let target = this_device(&laptop.core).await;
    outgoing(&fixture.phone.core, LAPTOP, &target).await;
    (install, laptop, target)
}

fn refuse(status: u16, code: &'static str, retry_after: Option<u64>) -> BlobFault {
    BlobFault::Refuse {
        status,
        code,
        retry_after,
        after_forward: false,
    }
}

#[tokio::test]
async fn temporary_get_refusals_retry_the_same_archive_after_the_cell_wait() {
    let fixture = Conversation::new().await;
    let proxy = Proxy::start_streaming_mailbox(fixture.cell.port).await;
    let (_install, laptop, target) = linked_through_proxy(&fixture, &proxy).await;
    let chat_id = chat(&laptop.core).await.id;
    proxy.fault(DOWNLOAD, refuse(502, "gateway", Some(1)));
    proxy.fault(DOWNLOAD, refuse(429, "rate_limited", Some(5)));

    send_now(&fixture.phone.core, &target).await;
    imported(&laptop.core, &chat_id).await;
    assert_eq!(texts(&page(&laptop.core, &chat_id, None).await.1), [BEFORE]);

    let seen = proxy.seen.lock().unwrap();
    let reads: Vec<_> = seen
        .iter()
        .filter(|one| one.request.starts_with(DOWNLOAD))
        .collect();
    let [gateway, limited, accepted] = reads.as_slice() else {
        panic!("expected exactly one retry per refusal, got {reads:?}");
    };
    assert!(gateway.status.contains(" 502 "));
    assert!(limited.status.contains(" 429 "));
    assert!(accepted.status.contains(" 200 "));
    assert_eq!(gateway.request, accepted.request);
    assert_eq!(limited.request, accepted.request);
    assert!(limited.at.duration_since(gateway.at) >= Duration::from_secs(1));
    assert!(accepted.at.duration_since(limited.at) >= Duration::from_secs(5));
}

#[tokio::test]
async fn an_expiry_receipt_survives_a_temporary_post_refusal_and_restart() {
    let fixture = Conversation::new().await;
    let proxy = Proxy::start_streaming_mailbox(fixture.cell.port).await;
    let (install, laptop, target) = linked_through_proxy(&fixture, &proxy).await;
    let chat_id = chat(&laptop.core).await.id;
    let (own, _) = group_ids(&fixture.phone_install, &fixture.phone_chat);
    let post = format!("POST /v1/groups/{own}/messages ");
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    proxy.fault(
        DOWNLOAD,
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    send_now(&fixture.phone.core, &target).await;
    timeout(Duration::from_secs(10), arrived.notified())
        .await
        .expect("the accepted pointer is being downloaded");
    // Isolate the expiry receipt: let the earlier positive receipt settle
    // while the first read cannot reach the client.
    own_outbox_idle(&install, &own).await;
    proxy.fault(DOWNLOAD, refuse(410, "blob_gone", None));
    proxy.fault(&post, refuse(500, "temporary", Some(2)));
    release.notify_one();
    eventually("the expiry receipt POST was refused", || async {
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|one| one.request.starts_with(&post) && one.status.contains(" 500 "))
            .then_some(())
    })
    .await;
    assert_eq!(laptop.core.history_state().await, HistoryState::Failed);
    laptop.stop().await;

    let laptop = install.start();
    imported(&laptop.core, &chat_id).await;
    assert_eq!(texts(&page(&laptop.core, &chat_id, None).await.1), [BEFORE]);
    let seen = proxy.seen.lock().unwrap();
    let expired = seen
        .iter()
        .find(|one| one.request.starts_with(DOWNLOAD) && one.status.contains(" 410 "))
        .unwrap();
    let refused = seen
        .iter()
        .position(|one| one.request.starts_with(&post) && one.status.contains(" 500 "))
        .unwrap();
    let retries = &seen[refused + 1..];
    assert!(
        retries
            .iter()
            .any(|one| one.request == seen[refused].request && one.status.contains(" 202 "))
    );
    assert!(retries.iter().any(|one| {
        one.request.starts_with(DOWNLOAD)
            && one.status.contains(" 200 ")
            && one.request != expired.request
    }));
}
