//! Delete only disposable accounts against the local cell (roadmap decision
//! 38; docs/guidelines/app.md F3/F5 and envelopes.md E2).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs;
use std::time::Duration;

use flare_core::Core;
use flare_core::outcome::{
    Accept, AccountState, ChatKind, CheckHandle, Contacts, CreateGroup, DeleteAccount, DeleteStep,
    Devices, Messages, SystemLine, TakeHandle,
};
use flare_core::secrets::SecretStore;
use tokio::time::{Instant, sleep_until};

use support::devices::link_install;
use support::people::{chat_named, connect, create_account, invite_link, make_account};
use support::proxy::{BlobFault, Proxy};
use support::{Cell, Device, eventually};

async fn disposable_cell() -> Cell {
    Cell::start_with(&[
        ("FLARE_SERVER", ""),
        ("FLARE_DIRECTORY", ""),
        ("FLARE_PEERS", ""),
        ("FLARE_VRF_KEY", ""),
        ("FLARE_METRICS_DIR", ""),
        ("FLARE_APNS_KEY", ""),
        ("FLARE_APNS_KEY_ID", ""),
        ("FLARE_APNS_TOPIC", ""),
        ("FLARE_FCM_SERVICE_ACCOUNT", ""),
        ("FLARE_TURN_KEY_ID", ""),
        ("FLARE_TURN_API_TOKEN", ""),
    ])
    .await
}

async fn reachable(core: &Core, name: &str) -> String {
    eventually("the contact has a usable reach grant", || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.reachable && row.name.as_deref() == Some(name))
            .map(|row| row.id)
    })
    .await
}

async fn own_id(core: &Core) -> String {
    let Devices::Ok { devices } = core.devices().await else {
        panic!("account has a signed roster");
    };
    devices
        .into_iter()
        .find(|row| row.this_device)
        .unwrap()
        .device_id
}

#[tokio::test]
async fn deletion_leaves_groups_frees_tokens_and_wipes() {
    let cell = disposable_cell().await;
    // The first verifiable key-log head needs the directory settle window.
    let genesis_settles = Instant::now() + Duration::from_secs(10);
    let install = Device::new(&cell.addr);
    let ann = install.start();
    create_account(&ann.core, "Ann").await;
    let ben = make_account(&cell, "Ben").await;
    let cara = make_account(&cell, "Cara").await;
    let dan = make_account(&cell, "Dan").await;
    connect(&ann, &ben).await;
    connect(&ann, &cara).await;
    let old_link = invite_link(&ann.core, false).await;
    let members = [
        reachable(&ann.core, "Ben").await,
        reachable(&ann.core, "Cara").await,
    ];
    assert!(matches!(
        ann.core.create_group("Three", &members, false).await,
        CreateGroup::Started { .. }
    ));
    let ben_chat = eventually("Ben's group is active", || async {
        chat_named(&ben.core, "Three")
            .await
            .filter(|chat| chat.kind == ChatKind::Group && chat.people == 3)
    })
    .await;
    sleep_until(genesis_settles).await;
    assert_eq!(
        ann.core.take_handle("deletiontest").await,
        TakeHandle::Taken {
            handle: "deletiontest".into()
        }
    );
    assert!(install.dir.path().join("flare.db").is_file());
    assert!(install.secrets.get("account").unwrap().is_some());
    let pending = install.dir.path().join("media/.orphan.part");
    fs::create_dir_all(pending.parent().unwrap()).unwrap();
    fs::write(pending, b"partial ciphertext").unwrap();

    assert_eq!(ann.core.delete_account().await, DeleteAccount::Deleted);
    eventually("Ben sees Ann's voluntary leave", || async {
        let Messages::Ok { messages, .. } = ben.core.messages(&ben_chat.id, None, None).await else {
            return None;
        };
        messages
            .iter()
            .any(|message| {
                matches!(message.system.as_deref(),
                    Some(SystemLine::MemberLeft { member }) if member.name.as_deref() == Some("Ann"))
            })
            .then_some(())
    })
    .await;
    // A well-formed link with a revoked selector is Spent, not Invalid.
    assert_eq!(dan.core.accept(&old_link).await, Accept::Spent);
    // Availability reads the released slot; taking it again additionally
    // waits for the directory to settle the signed free.
    assert_eq!(
        dan.core.check_handle("deletiontest").await,
        CheckHandle::Free
    );
    assert_eq!(ann.core.account().await, AccountState::None);
    assert_only_writer_inode(install.dir.path());
    assert!(install.secrets.get("account").unwrap().is_none());
}

#[tokio::test]
async fn a_second_call_is_no_account() {
    let cell = disposable_cell().await;
    let install = Device::new(&cell.addr);
    let (core, _) = install.open();
    create_account(&core, "Ann").await;
    assert_eq!(core.delete_account().await, DeleteAccount::Deleted);
    assert_eq!(core.delete_account().await, DeleteAccount::NoAccount);
}

#[tokio::test]
async fn a_siblings_rate_limit_never_advances_to_this_device() {
    let cell = disposable_cell().await;
    let proxy = Proxy::start_streaming_mailbox(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let install = Device::new(&addr);
    let ann = install.start();
    create_account(&ann.core, "Ann").await;
    let sibling = Device::new(&cell.addr);
    link_install(&sibling, &ann, "Tablet").await;
    let (tablet, _) = sibling.open();
    let own = format!("DELETE /v1/devices/{} ", own_id(&ann.core).await);
    let other = format!("DELETE /v1/devices/{} ", own_id(&tablet).await);
    proxy.fault(
        &other,
        BlobFault::Refuse {
            status: 429,
            code: "rate_limited",
            retry_after: Some(1),
            after_forward: false,
        },
    );
    assert_eq!(
        ann.core.delete_account().await,
        DeleteAccount::RateLimited {
            step: DeleteStep::RemoveOtherDevices
        }
    );
    assert!(matches!(
        ann.core.account().await,
        AccountState::Ready { .. }
    ));
    assert!(
        !proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.request.starts_with(&own))
    );

    assert_eq!(ann.core.delete_account().await, DeleteAccount::Deleted);
    let seen = proxy.seen.lock().unwrap();
    let removed = |prefix: &str| {
        seen.iter()
            .position(|entry| {
                entry.request.starts_with(prefix) && entry.status.contains(" 204 ") && entry.signed
            })
            .expect("cell confirms exact device removal")
    };
    assert!(removed(&other) < removed(&own));
}

#[tokio::test]
async fn restart_after_losing_the_real_cell_removal_reply() {
    let cell = disposable_cell().await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let install = Device::new(&addr);
    let (core, _) = install.open();
    create_account(&core, "Ann").await;
    let own = format!("DELETE /v1/devices/{} ", own_id(&core).await);
    *proxy.lose.lock().unwrap() = Some(own.clone());
    assert_eq!(
        core.delete_account().await,
        DeleteAccount::Unreachable {
            step: DeleteStep::RemoveThisDevice
        }
    );
    assert!(proxy.seen.lock().unwrap().iter().any(|entry| {
        entry.request.starts_with(&own)
            && entry.status.contains(" 204 ")
            && entry.lost
            && entry.signed
    }));
    assert!(install.dir.path().join("flare.db").is_file());
    assert!(install.secrets.get("account").unwrap().is_some());
    drop(core);

    let (restarted, _) = install.open();
    assert_eq!(restarted.account().await, AccountState::None);
    assert!(proxy.seen.lock().unwrap().iter().any(|entry| {
        entry.request.starts_with(&own)
            && entry.status.contains(" 401 ")
            && serde_json::from_str::<serde_json::Value>(&entry.body)
                .is_ok_and(|problem| problem["code"] == "signature")
            && entry.signed
    }));
    assert_only_writer_inode(install.dir.path());
    assert!(install.secrets.get("account").unwrap().is_none());
}

fn assert_only_writer_inode(dir: &std::path::Path) {
    let mut entries = fs::read_dir(dir).unwrap();
    assert_eq!(entries.next().unwrap().unwrap().file_name(), "flare.lock");
    assert!(entries.next().is_none());
}

#[tokio::test]
async fn an_unmarked_signature_conflict_does_not_wipe() {
    let cell = disposable_cell().await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let install = Device::new(&addr);
    let (core, _) = install.open();
    create_account(&core, "Ann").await;
    let own = format!("DELETE /v1/devices/{} ", own_id(&core).await);
    let refuse = |prefix: &str, status, code| {
        proxy.fault(
            prefix,
            BlobFault::Refuse {
                status,
                code,
                retry_after: None,
                after_forward: false,
            },
        )
    };
    refuse("GET /v1/devices ", 401, "signature");
    refuse("GET /v1/devices ", 401, "signature");
    assert_eq!(
        core.delete_account().await,
        DeleteAccount::Failed {
            step: DeleteStep::RemoveOtherDevices
        }
    );
    assert!(matches!(core.account().await, AccountState::Ready { .. }));
    assert!(
        !proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.request.starts_with(&own))
    );
}

#[tokio::test]
async fn a_marked_unrelated_401_does_not_wipe() {
    let cell = disposable_cell().await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let install = Device::new(&addr);
    let (core, _) = install.open();
    create_account(&core, "Ann").await;
    let own = format!("DELETE /v1/devices/{} ", own_id(&core).await);
    proxy.fault(
        &own,
        BlobFault::Refuse {
            status: 401,
            code: "delivery_token",
            retry_after: None,
            after_forward: false,
        },
    );
    assert_eq!(
        core.delete_account().await,
        DeleteAccount::Failed {
            step: DeleteStep::RemoveThisDevice
        }
    );
    assert!(install.dir.path().join("flare.db").is_file());
    assert!(install.secrets.get("account").unwrap().is_some());
    assert_eq!(core.delete_account().await, DeleteAccount::Deleted);
}
