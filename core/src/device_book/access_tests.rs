//! Live authentication refusals remain distinct from MLS removal
//! (ARCHITECTURE.md D5/D14; docs/guidelines/keys.md K1 and app.md F3).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use crate::outcome::{Accept, AccountState, Devices};
use crate::session::Failure;
use crate::support::{
    Cell, Device,
    people::{create_account, invite_link},
    proxy::{BlobFault, Proxy},
};

const LIST: &str = "GET /v1/devices ";

fn denied() -> BlobFault {
    BlobFault::Refuse {
        status: 401,
        code: "signature",
        retry_after: None,
        after_forward: false,
    }
}

#[tokio::test]
async fn a_correctable_nonce_retry_does_not_suspend_the_account() {
    let cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let mut install = Device::new(&cell.addr);
    install.addr.base.clone_from(&proxy.base);
    let (core, _) = install.open();
    create_account(&core, "Ana").await;
    proxy.fault(LIST, denied());
    assert!(matches!(core.devices().await, Devices::Ok { .. }));
    assert!(matches!(core.account().await, AccountState::Ready { .. }));
    let seen = proxy.seen.lock().unwrap();
    let lists: Vec<_> = seen
        .iter()
        .filter(|entry| entry.request.starts_with(LIST))
        .collect();
    assert!(
        matches!(lists.as_slice(), [first, second] if first.signed && first.status.contains(" 401 ")
        && second.signed && second.status.contains(" 200 "))
    );
}

#[tokio::test]
async fn an_authenticated_probe_at_the_wrong_cell_cannot_mark_local_access_lost() {
    let home = Cell::start().await;
    let other = Cell::start().await;
    let mut install = Device::new(&home.addr);
    let (original, _) = install.open();
    create_account(&original, "Ana").await;
    original.ensure_own_group().await.unwrap();
    let own = original
        .with_session(|s| Ok(crate::store::own::delivery_id(s.store.conn())?.unwrap()))
        .await
        .unwrap();
    drop(original);
    // Point the fixture's transport at a different real server without
    // changing the recorded signing host or the original vault.
    install.addr.base.clone_from(&other.addr.base);
    let (wrong_cell, _) = install.open();
    let net = wrong_cell
        .with_session(|s| Ok(Arc::clone(&s.net)))
        .await
        .unwrap();
    let refused = wrong_cell.drain().await.unwrap_err();
    assert!(matches!(&refused, Failure::Net(error) if error.status() == Some(401)));
    wrong_cell.verify_mailbox_refusal(&net, &refused).await;
    assert!(matches!(
        wrong_cell.account().await,
        AccountState::Ready { .. }
    ));
    let state = wrong_cell
        .with_session(|s| {
            Ok(crate::store::chats::target_by_id(s.store.conn(), &own)?
                .unwrap()
                .state)
        })
        .await
        .unwrap();
    assert_eq!(state, crate::store::chats::ChatState::Active);
}

#[tokio::test]
async fn a_fresh_refusal_pauses_without_erasing_and_explicit_retry_recovers() {
    let cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let mut install = Device::new(&cell.addr);
    install.addr.base.clone_from(&proxy.base);
    let (core, _) = install.open();
    create_account(&core, "Ana").await;
    for _ in 0..2 {
        proxy.fault("GET /v1/mailbox?follow=false ", denied());
    }
    proxy.fault(LIST, denied());
    proxy.fault(LIST, denied());
    let failure = core.drain().await.unwrap_err();
    let net = core.with_session(|s| Ok(Arc::clone(&s.net))).await.unwrap();
    core.verify_mailbox_refusal(&net, &failure).await;
    assert!(matches!(
        core.account().await,
        AccountState::DeviceAccessLost { .. }
    ));
    let inviter = Device::new(&cell.addr);
    let (ben, _) = inviter.open();
    create_account(&ben, "Ben").await;
    let invite = invite_link(&ben, false).await;
    assert_eq!(core.accept(&invite).await, Accept::Failed);
    assert!(
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.request.starts_with("POST /v1/key-packages/claim "))
    );
    drop(core);
    let (reopened, _) = install.open();
    assert!(matches!(
        reopened.account().await,
        AccountState::DeviceAccessLost { .. }
    ));
    let ready = tokio::time::timeout(Duration::from_secs(3), reopened.retry_device_access())
        .await
        .unwrap();
    assert!(matches!(ready, AccountState::Ready { .. }));
    assert!(matches!(reopened.devices().await, Devices::Ok { .. }));
    assert!(matches!(
        reopened.accept(&invite).await,
        Accept::Started { .. }
    ));
}

#[tokio::test]
async fn a_generic_gateway_401_does_not_suspend_the_device() {
    let cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let mut install = Device::new(&cell.addr);
    install.addr.base.clone_from(&proxy.base);
    let (core, _) = install.open();
    create_account(&core, "Ana").await;
    for _ in 0..2 {
        proxy.fault("GET /v1/mailbox?follow=false ", denied());
    }
    proxy.fault(
        LIST,
        BlobFault::Refuse {
            status: 401,
            code: "gateway_auth",
            retry_after: None,
            after_forward: false,
        },
    );
    let failure = core.drain().await.unwrap_err();
    let net = core.with_session(|s| Ok(Arc::clone(&s.net))).await.unwrap();
    core.verify_mailbox_refusal(&net, &failure).await;
    assert!(matches!(core.account().await, AccountState::Ready { .. }));
}
