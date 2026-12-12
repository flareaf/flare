//! Exercise the distinction between window cell and account home against a
//! real forwarded link and fail closed on an offered host outside the roster
//! (ARCHITECTURE.md D12–D14; cells.md C2/C7; keys.md K8).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::time::Duration;

use super::{
    code::LinkCode,
    offer::{self, Offer, Seed},
    window,
};
use crate::outcome::{AccountState, ConfirmLink, LinkOffer, OfferLink, OpenLink, ServerInfo};
use crate::support::{Device, federation::CellPair, people::create_account};

#[tokio::test]
async fn the_window_can_live_on_a_different_cell_than_the_account() {
    let pair = CellPair::start().await;
    let approver = Device::new(&pair.home.addr);
    let (phone, _) = approver.open();
    create_account(&phone, "Ana").await;
    let install = Device::new(&pair.other.addr);
    let open = || install.open().0.with_test_cells(pair.ports()).unwrap();
    let laptop = open();
    assert_home(
        &laptop.server_info().await,
        &pair.other.addr.host,
        false,
        true,
    );
    let OpenLink::Open {
        attempt_id,
        link,
        expires_at,
        ..
    } = laptop.open_link_window("Laptop").await
    else {
        panic!("could not open a real link window");
    };
    let code = LinkCode::parse(&link).unwrap();
    assert_eq!(code.window_id.host(), pair.other.addr.host);
    assert!((1..=600).contains(&expires_at.saturating_sub(crate::clock::unix_seconds())));
    let OfferLink::Offered { comparison } = phone.offer_link(&link).await else {
        panic!("the offer was not accepted across the two cells");
    };
    assert!(
        matches!(laptop.wait_link_offer(&attempt_id).await, LinkOffer::Offered { server, account_name, comparison: shown, .. }
        if server == "test.server" && account_name == "Ana" && comparison == shown)
    );
    assert_eq!(laptop.account().await, AccountState::None);
    assert!(matches!(
        laptop.confirm_link(&attempt_id, &comparison).await,
        ConfirmLink::Linked { .. }
    ));
    assert_home(
        &laptop.server_info().await,
        &pair.home.addr.host,
        true,
        false,
    );
    drop(laptop);
    let restarted = open();
    assert!(matches!(
        restarted.account().await,
        AccountState::Ready { .. }
    ));
    let origin = phone.read_vault().await.unwrap().unwrap();
    let linked = restarted.read_vault().await.unwrap().unwrap();
    assert!(origin.identity == linked.identity);
    assert_home(
        &restarted.server_info().await,
        &pair.home.addr.host,
        true,
        false,
    );
}

#[tokio::test]
async fn an_offer_cannot_redirect_registration_to_an_unlisted_home() {
    let pair = CellPair::start().await;
    let approver = Device::new(&pair.home.addr);
    let (phone, _) = approver.open();
    create_account(&phone, "Ana").await;
    let install = Device::new(&pair.other.addr);
    let (laptop, _) = install.open();
    let OpenLink::Open {
        attempt_id, link, ..
    } = laptop.open_link_window("Laptop").await
    else {
        panic!("could not open a real link window");
    };
    let code = LinkCode::parse(&link).unwrap();
    let vault = phone.read_vault().await.unwrap().unwrap();
    let id = "aaaaaaaaaaaaaaaaaaaaaaaaaa@unlisted.test";
    let sealed = offer::seal(
        &Offer {
            identity_seed: Seed::new(vault.identity.as_bytes()),
            recovery_key: None,
            server: "test.server".to_owned(),
            cell_host: "unlisted.test".to_owned(),
            own_group_id: id.to_owned(),
            account_name: "Ana".to_owned(),
            approver: "Phone".to_owned(),
            approver_device_id: id.to_owned(),
        },
        &code.device_key,
        &code.window_id,
    )
    .unwrap();
    let net = phone
        .with_session(|session| Ok(std::sync::Arc::clone(&session.net)))
        .await
        .unwrap();
    window::offer(&net, &code.window_id, &sealed).await.unwrap();
    assert_eq!(
        laptop.wait_link_offer(&attempt_id).await,
        LinkOffer::ForeignServer
    );
    assert_eq!(
        laptop.confirm_link(&attempt_id, "").await,
        ConfirmLink::Invalid
    );
    assert_eq!(laptop.account().await, AccountState::None);
    assert!(laptop.read_vault().await.unwrap().is_none());
}

#[tokio::test]
async fn copied_account_and_device_names_do_not_confirm_the_intended_account() {
    let cell = crate::support::Cell::start().await;
    let intended_install = Device::new(&cell.addr);
    let lookalike_install = Device::new(&cell.addr);
    let (intended, _) = intended_install.open();
    let (lookalike, _) = lookalike_install.open();
    create_account(&intended, "Ana").await;
    create_account(&lookalike, "Ana").await;
    let install = Device::new(&cell.addr);
    let (joining, _) = install.open();
    let (id, link) = crate::support::devices::open_window(&joining, "Laptop").await;
    let code = LinkCode::parse(&link).unwrap();
    let identity = intended.with_session(|s| Ok(s.identity)).await.unwrap();
    let expected = offer::comparison(&identity, &code.device_key, &code.window_id);
    let other = crate::support::devices::approve_link(&lookalike, &link).await;
    assert!(matches!(joining.wait_link_offer(&id).await,
        LinkOffer::Offered { account_name, approved_on, comparison, .. }
        if account_name == "Ana" && approved_on == "Ana" && comparison == other));
    assert_eq!(
        joining.confirm_link(&id, &expected).await,
        ConfirmLink::ComparisonMismatch
    );
    assert_eq!(joining.account().await, AccountState::None);
    assert!(joining.read_vault().await.unwrap().is_none());
}

#[tokio::test]
async fn cancelling_an_attempt_interrupts_its_only_long_poll() {
    let cell = crate::support::Cell::start().await;
    let install = Device::new(&cell.addr);
    let (laptop, _) = install.open();
    let OpenLink::Open { attempt_id, .. } = laptop.open_link_window("Laptop").await else {
        panic!("could not open a real link window");
    };
    let mut poll = std::pin::pin!(laptop.wait_link_offer(&attempt_id));
    tokio::select! {
        result = &mut poll => panic!("a waiting window replied early: {result:?}"),
        () = tokio::time::sleep(Duration::from_millis(80)) => (),
    }
    assert_eq!(laptop.wait_link_offer(&attempt_id).await, LinkOffer::Busy);
    assert_eq!(
        laptop.cancel_link(&attempt_id).await,
        crate::outcome::CancelLink::Done
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), poll)
            .await
            .unwrap(),
        LinkOffer::Idle
    );
}

#[tokio::test]
async fn a_welcome_claimed_before_the_registration_replay_still_opens() {
    use crate::outcome::{GroupChange, Publish};
    use crate::store::{account, own};
    use crate::support::{Cell, devices, proxy::Proxy};

    let cell = Cell::start().await;
    let phone = Device::new(&cell.addr);
    let (approver, _) = phone.open();
    create_account(&approver, "Phone").await;
    let proxy = Proxy::start(cell.port).await;
    let mut address = cell.addr.clone();
    address.base.clone_from(&proxy.base);
    let install = Device::new(&address);
    let (joining, _) = install.open();
    let (id, link) = devices::open_window(&joining, "Laptop").await;
    let comparison = devices::approve_link(&approver, &link).await;
    devices::wait_for_offer(&joining, &id).await;
    *proxy.lose.lock().unwrap() = Some("POST /v1/devices ".into());
    assert_eq!(
        joining.confirm_link(&id, &comparison).await,
        ConfirmLink::Unreachable
    );
    drop(joining);

    // The home cell issues the Welcome against the first (now spent)
    // package before the joiner learns its id from the idempotent replay.
    assert_eq!(approver.add_own_devices().await, GroupChange::Pending);
    approver.flush().await.unwrap();
    let (reopened, _) = install.open();
    assert!(matches!(reopened.publish().await, Publish::Ready { .. }));
    reopened
        .with_session(|s| {
            let held = account::key_packages_all(s.store.conn())?;
            assert_eq!(
                held.iter().filter(|row| row.withdrawn).count(),
                crate::account::BATCH
            );
            Ok(())
        })
        .await
        .unwrap();
    reopened.drain().await.unwrap();
    reopened
        .with_session(|s| {
            let group = own::delivery_id(s.store.conn())?.unwrap();
            let mls_id = own::approved(s.store.conn(), &group)?.flatten().unwrap();
            assert!(
                s.mls
                    .load_group(&mls_id)?
                    .is_some_and(|group| group.is_active())
            );
            Ok(())
        })
        .await
        .unwrap();
}

fn assert_home(info: &ServerInfo, host: &str, media: bool, calls: bool) {
    assert!(
        matches!(info, ServerInfo::Known {
        cell, media: found_media, calls: found_calls, ..
    } if cell == host && *found_media == media && *found_calls == calls),
        "wrong cell capabilities: {info:?}"
    );
}
