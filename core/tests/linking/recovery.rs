//! Device registration resumes from the encrypted install rather than a link
//! window, across lost responses and process death (D12; keys.md K1/K8/K12).

use flare_core::outcome::{
    AccountState, CancelLink, ConfirmLink, Event, LinkOffer, Notices, OfferLink, OpenLink, Publish,
};
use serde_json::Value;

use crate::support::{
    Cell, Device,
    devices::{approve_link, link_device, open_window, wait_for_offer},
    eventually,
    people::{create_account, make_account},
    proxy::{BlobFault, Proxy},
};

const REGISTER: &str = "POST /v1/devices ";
const ACCOUNT: &str = "POST /v1/accounts ";

async fn offered_joiner() -> (Cell, Proxy, Device, flare_core::Core, String, String) {
    let cell = Cell::start().await;
    let approver = make_account(&cell, "Home").await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let joiner = Device::new(&addr);
    let (before, _) = joiner.open();
    let OpenLink::Open {
        attempt_id, link, ..
    } = before.open_link_window("Laptop").await
    else {
        panic!("real link window did not open");
    };
    let comparison = approve_link(&approver.core, &link).await;
    assert!(matches!(
        before.wait_link_offer(&attempt_id).await,
        LinkOffer::Offered { .. }
    ));
    (cell, proxy, joiner, before, attempt_id, comparison)
}

#[tokio::test]
async fn accepted_registration_replays_identically_after_the_answer_is_lost() {
    let (_cell, proxy, joiner, before, attempt_id, comparison) = offered_joiner().await;
    assert_no_registration(&proxy);
    *proxy.lose.lock().unwrap() = Some(REGISTER.to_owned());
    assert_eq!(
        before.confirm_link(&attempt_id, &comparison).await,
        ConfirmLink::Unreachable
    );
    assert_eq!(
        before.cancel_link(&attempt_id).await,
        CancelLink::AlreadyConfirmed
    );
    assert!(matches!(
        before.account().await,
        AccountState::Unpublished { .. }
    ));
    drop(before);

    let (restarted, _) = joiner.open();
    assert!(matches!(restarted.link_state().await, LinkOffer::Idle));
    // Resumed as the CLI resumes it, without a new window (task 22).
    assert!(matches!(
        restarted.resume_link().await,
        Some(Publish::Ready { .. })
    ));
    assert_eq!(restarted.resume_link().await, None, "already published");
    let seen = proxy.seen.lock().unwrap();
    let attempts: Vec<_> = seen
        .iter()
        .filter(|entry| entry.request.starts_with(REGISTER))
        .collect();
    let [accepted, replay] = attempts.as_slice() else {
        panic!("expected two device registrations");
    };
    assert!(accepted.lost && accepted.status.contains(" 201 "));
    assert!(!replay.lost && replay.status.contains(" 200 "));
    assert!(accepted.request_digest.is_some());
    assert_eq!(accepted.request_digest, replay.request_digest);
    let identity = |body: &str| -> (String, String) {
        let value: Value = serde_json::from_str(body).unwrap();
        (
            value["device_id"].as_str().unwrap().into(),
            value["credential"].as_str().unwrap().into(),
        )
    };
    assert_eq!(identity(&accepted.body), identity(&replay.body));
    // The replay itself only confirms the device, so refill still uploads.
    let refill = seen
        .iter()
        .find(|entry| {
            entry.request.starts_with("PUT /v1/devices/")
                && entry.request.contains("/key-packages ")
        })
        .expect("new ordinary packages were provisioned");
    assert!(!accepted.package_digests.is_empty() && !refill.package_digests.is_empty());
    assert!(
        refill
            .package_digests
            .iter()
            .all(|digest| !accepted.package_digests.contains(digest))
    );
    assert!(!seen.iter().any(|entry| entry.request.starts_with(ACCOUNT)));
}

#[tokio::test]
async fn a_confirmed_install_can_restart_before_its_first_registration_request() {
    let (_cell, proxy, joiner, before, attempt_id, comparison) = offered_joiner().await;
    proxy.fault(
        "POST /v1/auth/challenges ",
        BlobFault::Refuse {
            status: 503,
            code: "busy",
            retry_after: None,
            after_forward: false,
        },
    );
    assert_eq!(
        before.confirm_link(&attempt_id, &comparison).await,
        ConfirmLink::Busy
    );
    assert_no_registration(&proxy);
    assert!(matches!(
        before.account().await,
        AccountState::Unpublished { .. }
    ));
    drop(before);

    let (restarted, _) = joiner.open();
    assert!(matches!(
        restarted.confirm_link(&attempt_id, "").await,
        ConfirmLink::Linked { .. }
    ));
    let seen = proxy.seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .filter(|entry| entry.request.starts_with(REGISTER))
            .count(),
        1
    );
    assert!(!seen.iter().any(|entry| entry.request.starts_with(ACCOUNT)));
}

#[tokio::test]
async fn a_lost_offer_reply_and_restart_still_notify_the_other_device_once() {
    let cell = Cell::start().await;
    let mut install = Device::new(&cell.addr);
    let phone = install.start();
    create_account(&phone.core, "Phone").await;
    let laptop = link_device(&cell, &phone, "Laptop").await;
    eventually("Laptop has been admitted to the own group", || async {
        phone
            .events
            .lock()
            .unwrap()
            .contains(&Event::DevicesChanged)
            .then_some(())
    })
    .await;
    phone.stop().await;

    let proxy = Proxy::start(cell.port).await;
    install.addr.base.clone_from(&proxy.base);
    let (approver, _) = install.open();
    let tablet = Device::new(&cell.addr);
    let (joining, _) = tablet.open();
    let (attempt, link) = open_window(&joining, "Tablet").await;
    *proxy.lose.lock().unwrap() = Some("PUT /v1/link-windows/".into());
    let OfferLink::Offered { comparison } = approver.offer_link(&link).await else {
        panic!("the cell kept the exact saved offer");
    };
    {
        let records = proxy.seen.lock().unwrap();
        let put = records
            .iter()
            .find(|entry| entry.request.starts_with("PUT /v1/link-windows/"))
            .unwrap();
        assert!(put.lost && put.status.contains(" 204 ") && put.request_digest.is_some());
    }
    drop(approver);
    wait_for_offer(&joining, &attempt).await;
    assert!(matches!(
        joining.confirm_link(&attempt, &comparison).await,
        ConfirmLink::Linked { .. }
    ));
    drop(joining);

    install.addr.base.clone_from(&cell.addr.base);
    let phone = install.start();
    let tablet = tablet.start();
    let tablet_notice = eventually("the non-approving device sees the link notice", || async {
        let Notices::Ok { notices } = laptop.core.notices().await else {
            return None;
        };
        notices.into_iter().find(|notice| notice.name == "Tablet")
    })
    .await;
    assert_eq!(tablet_notice.approved_on, "Phone");
    assert_eq!(phone.core.notices().await, Notices::Ok { notices: vec![] });
    assert_eq!(tablet.core.notices().await, Notices::Ok { notices: vec![] });
    assert_eq!(
        laptop
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event
                == Event::AccountNotice {
                    notice_id: tablet_notice.id.clone()
                })
            .count(),
        1,
    );
}

#[tokio::test]
async fn a_rate_limited_poll_honors_the_cell_delay() {
    let cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let device = Device::new(&addr);
    let (core, _) = device.open();
    let (attempt, _) = open_window(&core, "Laptop").await;
    const POLL: &str = "GET /v1/link-windows/";
    proxy.fault(
        POLL,
        BlobFault::Refuse {
            status: 429,
            code: "rate_limit",
            retry_after: Some(15),
            after_forward: false,
        },
    );
    assert_eq!(core.wait_link_offer(&attempt).await, LinkOffer::RateLimited);
    assert_eq!(core.wait_link_offer(&attempt).await, LinkOffer::RateLimited);
    assert_eq!(
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.request.starts_with(POLL))
            .count(),
        1
    );
    assert_no_registration(&proxy);
}

#[tokio::test]
async fn an_expired_window_cannot_install_an_account() {
    let cell = Cell::start().await;
    let phone = make_account(&cell, "Home").await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let device = Device::new(&addr);
    let (core, _) = device.open();
    let (attempt, link) = open_window(&core, "Laptop").await;
    rusqlite::Connection::open(cell.database())
        .unwrap()
        .execute("UPDATE link_windows SET expires_at = unixepoch() - 1", [])
        .unwrap();
    assert_eq!(phone.core.offer_link(&link).await, OfferLink::Expired);
    assert_eq!(core.wait_link_offer(&attempt).await, LinkOffer::Expired);
    assert_eq!(core.confirm_link(&attempt, "").await, ConfirmLink::Invalid);
    assert_eq!(core.account().await, AccountState::None);
    assert_no_registration(&proxy);
}

#[tokio::test]
async fn confirmation_checks_that_the_cached_offer_has_not_expired_at_the_cell() {
    let (cell, proxy, joiner, core, attempt, comparison) = offered_joiner().await;
    rusqlite::Connection::open(cell.database())
        .unwrap()
        .execute("UPDATE link_windows SET expires_at = unixepoch() - 1", [])
        .unwrap();
    assert_eq!(
        core.confirm_link(&attempt, &comparison).await,
        ConfirmLink::Expired
    );
    assert_eq!(core.account().await, AccountState::None);
    assert!(!joiner.dir.path().join("flare.db").exists());
    assert_no_registration(&proxy);
}

#[derive(Default)]
struct LostKeychainReply {
    values: flare_core::secrets::MemorySecrets,
    dropped: std::sync::atomic::AtomicBool,
}

impl flare_core::secrets::SecretStore for LostKeychainReply {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, flare_core::secrets::SecretError> {
        self.values.get(name)
    }

    fn put(&self, name: &str, value: &[u8]) -> Result<(), flare_core::secrets::SecretError> {
        self.values.put(name, value)?;
        if self
            .dropped
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            Ok(())
        } else {
            Err(flare_core::secrets::SecretError::Unavailable)
        }
    }

    fn delete(&self, name: &str) -> Result<(), flare_core::secrets::SecretError> {
        self.values.delete(name)
    }
}

#[tokio::test]
async fn losing_the_first_keychain_answer_writes_no_registration() {
    let cell = Cell::start().await;
    let phone = make_account(&cell, "Home").await;
    let proxy = Proxy::start(cell.port).await;
    let directory = tempfile::tempdir().unwrap();
    let keychain = std::sync::Arc::new(LostKeychainReply::default());
    let open = || {
        flare_core::Core::new(
            flare_core::Settings {
                data_dir: directory.path().to_path_buf(),
                cell: flare_core::CellAddr {
                    host: cell.addr.host.clone(),
                    base: proxy.base.clone(),
                },
                server: "test.server".into(),
            },
            keychain.clone(),
            Box::new(|_| ()),
        )
    };
    let before = open();
    let (old_attempt, link) = open_window(&before, "Laptop").await;
    let comparison = approve_link(&phone.core, &link).await;
    wait_for_offer(&before, &old_attempt).await;
    assert_eq!(
        before.confirm_link(&old_attempt, &comparison).await,
        ConfirmLink::Failed
    );
    assert!(!directory.path().join("flare.db").exists());
    assert_no_registration(&proxy);
    drop(before);

    let restarted = open();
    assert_eq!(restarted.account().await, AccountState::None);
    assert_eq!(
        restarted.confirm_link(&old_attempt, &comparison).await,
        ConfirmLink::Invalid
    );
    let (fresh_attempt, link) = open_window(&restarted, "Laptop").await;
    let comparison = approve_link(&phone.core, &link).await;
    wait_for_offer(&restarted, &fresh_attempt).await;
    assert_no_registration(&proxy);
    assert!(matches!(
        restarted.confirm_link(&fresh_attempt, &comparison).await,
        ConfirmLink::Linked { .. }
    ));
}

fn assert_no_registration(proxy: &Proxy) {
    assert!(
        proxy.seen.lock().unwrap().iter().all(
            |entry| !entry.request.starts_with(ACCOUNT) && !entry.request.starts_with(REGISTER)
        )
    );
}
