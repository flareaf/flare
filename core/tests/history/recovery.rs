//! Recover history from a real post-ACK download cut and a later Welcome
//! (ARCHITECTURE.md D12; docs/guidelines/delivery.md D12/D13).

use std::sync::Arc;
use std::time::Duration;

use flare_core::outcome::{HistoryState, MessageState, RemoveDevice, SendHistory};
use tokio::sync::Notify;
use tokio::time::timeout;

use super::mailbox::{
    DelayedWelcome, acknowledged, group_ids, next_sequence, own_messages, pending_welcome,
};
use super::support::devices::link_install;
use super::support::eventually;
use super::support::people::{chat_named, connect, has_message, make_account, send};
use super::support::proxy::{BlobFault, Proxy};
use super::{
    BEFORE, Conversation, LAPTOP, chat, delivered, imported, outgoing, page, send_now, settled,
    texts, this_device,
};

const DOWNLOAD: &str = "GET /v1/blobs/";

#[tokio::test]
async fn an_expired_pointer_requests_a_new_archive_from_an_eligible_device() {
    let fixture = Conversation::new().await;
    let proxy = Proxy::start_streaming_mailbox(fixture.cell.port).await;
    let mut install = fixture.install();
    install.addr.base.clone_from(&proxy.base);
    link_install(&install, &fixture.phone, LAPTOP).await;
    let laptop = install.start();
    let target = this_device(&laptop.core).await;
    outgoing(&fixture.phone.core, LAPTOP, &target).await;
    proxy.fault(
        DOWNLOAD,
        BlobFault::Refuse {
            status: 410,
            code: "blob_gone",
            retry_after: None,
            after_forward: false,
        },
    );
    send_now(&fixture.phone.core, &target).await;
    let chat_id = chat(&laptop.core).await.id;
    imported(&laptop.core, &chat_id).await;
    settled(&fixture.phone.core, &target).await;

    {
        let seen = proxy.seen.lock().unwrap();
        let first = seen
            .iter()
            .find(|one| one.request.starts_with(DOWNLOAD) && one.status.contains(" 410 "))
            .unwrap();
        let accepted = seen
            .iter()
            .find(|one| one.request.starts_with(DOWNLOAD) && one.status.contains(" 200 "))
            .unwrap();
        assert_ne!(
            first.request, accepted.request,
            "expiry replaces the blob, not just the read"
        );
        assert!(
            !accepted.signed,
            "a history read never counts against the relay"
        );
    }
    assert_eq!(texts(&page(&laptop.core, &chat_id, None).await.1), [BEFORE]);
}

#[tokio::test]
async fn a_pointer_survives_an_interrupted_read_and_a_later_chat_welcome() {
    const CAM: &str = "Cam";
    const CAM_BEFORE: &str = "written before the later chat Welcome";

    let fixture = Conversation::new().await;
    let cam = make_account(&fixture.cell, CAM).await;
    let (cam_chat, cam_peer_chat) = connect(&fixture.phone, &cam).await;
    send(&fixture.phone.core, &cam_chat, CAM_BEFORE).await;
    has_message(
        &cam.core,
        &cam_peer_chat,
        CAM_BEFORE,
        MessageState::Received,
    )
    .await;
    has_message(
        &fixture.phone.core,
        &cam_chat,
        CAM_BEFORE,
        MessageState::Sent,
    )
    .await;

    let proxy = Proxy::start_streaming_mailbox(fixture.cell.port).await;
    let mut install = fixture.install();
    install.addr.base.clone_from(&proxy.base);
    link_install(&install, &fixture.phone, LAPTOP).await;
    let (own, cam_group) = group_ids(&fixture.phone_install, &cam_chat);
    let (_, ben_group) = group_ids(&fixture.phone_install, &fixture.phone_chat);
    let (stopped, _) = install.open();
    let target = this_device(&stopped).await;
    drop(stopped);
    for group in [&own, &ben_group, &cam_group] {
        pending_welcome(&fixture.cell, &target, group).await;
    }
    eventually(
        "the authenticated older leaf can send to the stopped install",
        || async {
            matches!(
                fixture.phone.core.history_state().await,
                HistoryState::Outgoing { device_id, .. } if device_id == target
            )
            .then_some(())
        },
    )
    .await;
    let late = DelayedWelcome::hold(&fixture.cell, &target, cam_group);
    let start = next_sequence(&fixture.cell, &target);
    send_now(&fixture.phone.core, &target).await;
    settled(&fixture.phone.core, &target).await;
    let pointer = *own_messages(&fixture.cell, &target, &own, start)
        .last()
        .expect("the stopped device has a genuine own-group pointer");

    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    proxy.fault(
        DOWNLOAD,
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    // Ensure no unbroken retry wins the race against stopping the install.
    let hold_retry = Arc::new(Notify::new());
    proxy.fault(
        DOWNLOAD,
        BlobFault::HoldAndLose {
            arrived: Arc::new(Notify::new()),
            release: Arc::clone(&hold_retry),
        },
    );
    let laptop = install.start();
    timeout(Duration::from_secs(20), arrived.notified())
        .await
        .expect("an import fetch reaches the proxy");
    acknowledged(&fixture.cell, &target, pointer).await;
    let laptop_chat = chat(&laptop.core).await.id;
    assert!(page(&laptop.core, &laptop_chat, None).await.1.is_empty());
    assert!(chat_named(&laptop.core, CAM).await.is_none());

    // The real cell serves its final byte, then the relay loses the reply.
    // A counted signed fetch can delete the only history blob at this point.
    release.notify_one();
    let lost = eventually(
        "the cell finished the first read, but the client lost it",
        || async {
            proxy
                .seen
                .lock()
                .unwrap()
                .iter()
                .find(|seen| seen.request.starts_with(DOWNLOAD) && seen.lost)
                .cloned()
        },
    )
    .await;
    assert!(lost.status.contains(" 200 ") && !lost.signed);
    assert!(page(&laptop.core, &laptop_chat, None).await.1.is_empty());
    laptop.stop().await;
    hold_retry.notify_one();

    let retry = Proxy::start_streaming_mailbox(fixture.cell.port).await;
    install.addr.base.clone_from(&retry.base);
    let laptop = install.start();
    delivered(&laptop.core, &laptop_chat, BEFORE).await;
    let (summary, messages) = page(&laptop.core, &laptop_chat, None).await;
    assert_eq!(texts(&messages), [BEFORE]);
    assert_eq!(summary.unread, 0);
    assert!(
        chat_named(&laptop.core, CAM).await.is_none(),
        "history must not invent an unwelcomed chat"
    );
    assert!(retry.seen.lock().unwrap().iter().any(|seen| {
        seen.request == lost.request && seen.status.contains(" 200 ") && !seen.signed && !seen.lost
    }));

    laptop.stop().await;
    late.release(&fixture.cell);
    let laptop = install.start();
    let joined = eventually("the delayed ordinary Welcome installs Cam's chat", || {
        chat_named(&laptop.core, CAM)
    })
    .await;
    delivered(&laptop.core, &joined.id, CAM_BEFORE).await;
    let (summary, messages) = page(&laptop.core, &joined.id, None).await;
    assert_eq!(texts(&messages), [CAM_BEFORE]);
    assert_eq!(summary.unread, 0);
    imported(&laptop.core, &laptop_chat).await;
    assert_eq!(
        texts(&page(&laptop.core, &laptop_chat, None).await.1),
        [BEFORE]
    );
    assert_eq!(
        retry
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.request == lost.request)
            .count(),
        1
    );
}

#[tokio::test]
async fn a_second_history_adds_nothing() {
    let mut fixture = Conversation::new().await;
    let (tablet_install, tablet) = fixture.tablet_with_history().await;

    let receiver = Proxy::start_streaming_mailbox(fixture.cell.port).await;
    let mut laptop_install = fixture.install();
    laptop_install.addr.base.clone_from(&receiver.base);
    link_install(&laptop_install, &fixture.phone, LAPTOP).await;
    let laptop = laptop_install.start();
    let target = this_device(&laptop.core).await;
    let laptop_chat = chat(&laptop.core).await.id;
    outgoing(&fixture.phone.core, LAPTOP, &target).await;
    outgoing(&tablet.core, LAPTOP, &target).await;
    let own = group_ids(&fixture.phone_install, &fixture.phone_chat).0;

    // Keep both senders' authenticated state but stop their mailbox loops.
    // They can each start a transfer without receiving the other's pointer.
    laptop.stop().await;
    tablet.stop().await;
    fixture.phone.stop().await;
    let from = next_sequence(&fixture.cell, &target);
    let (phone, _) = fixture.phone_install.open();
    let (tablet, _) = tablet_install.open();
    tokio::join!(send_now(&phone, &target), send_now(&tablet, &target));
    drop((phone, tablet));

    // On reopen each sender's outbox flush precedes mailbox following.
    fixture.phone = fixture.phone_install.start();
    let tablet = tablet_install.start();
    settled(&fixture.phone.core, &target).await;
    settled(&tablet.core, &target).await;
    let pointers = own_messages(&fixture.cell, &target, &own, from);
    assert_eq!(
        pointers.len(),
        2,
        "both real sends reached the stopped recipient"
    );

    let laptop = laptop_install.start();
    acknowledged(&fixture.cell, &target, pointers[1]).await;
    imported(&laptop.core, &laptop_chat).await;
    assert_eq!(
        texts(&page(&laptop.core, &laptop_chat, None).await.1),
        [BEFORE]
    );
    let seen = receiver.seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .filter(|request| request.request.starts_with(DOWNLOAD))
            .count(),
        1,
        "the second authenticated pointer did not start another import",
    );
}

#[tokio::test]
async fn removal_during_upload_never_announces_the_history_key() {
    let fixture = Conversation::new().await;
    let laptop = fixture.install();
    link_install(&laptop, &fixture.phone, LAPTOP).await;
    let laptop = laptop.start();
    let target = this_device(&laptop.core).await;
    outgoing(&fixture.phone.core, LAPTOP, &target).await;
    let own_id = group_ids(&fixture.phone_install, &fixture.phone_chat).0;
    super::mailbox::own_outbox_idle(&fixture.phone_install, &own_id).await;
    fixture.phone.stop().await;

    let proxy = Proxy::start(fixture.cell.port).await;
    let mut install = fixture.phone_install;
    install.addr.base.clone_from(&proxy.base);
    let (phone, _) = install.open();
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    proxy.fault(
        "PATCH /v1/uploads/",
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    );
    let send = tokio::spawn({
        let phone = phone.clone();
        let target = target.clone();
        async move { phone.send_history(&target).await }
    });
    timeout(Duration::from_secs(5), arrived.notified())
        .await
        .unwrap();
    let removed = phone.remove_device(&target).await;
    release.notify_one();
    assert!(
        matches!(removed, RemoveDevice::Removing | RemoveDevice::Removed),
        "{removed:?}"
    );
    assert_eq!(
        timeout(Duration::from_secs(6), send)
            .await
            .unwrap()
            .unwrap(),
        SendHistory::NotAllowed
    );
    assert_eq!(phone.history_state().await, HistoryState::None);
    let private_post = format!("POST /v1/groups/{own_id}/messages ");
    let sent = proxy.seen.lock().unwrap();
    assert!(
        sent.iter()
            .any(|one| one.request.starts_with("PATCH /v1/uploads/") && one.lost)
    );
    assert!(
        !sent
            .iter()
            .any(|one| one.request.starts_with(&private_post)),
        "no history pointer was placed on the own group"
    );
}
