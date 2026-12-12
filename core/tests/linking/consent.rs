//! Consent and the one-offer alarm against a real cell
//! (ARCHITECTURE.md D12; docs/guidelines/keys.md K8).

use flare_core::CellAddr;
use flare_core::Core;
use flare_core::outcome::{
    AccountState, CancelLink, ConfirmLink, LinkInspection, LinkOffer, OfferLink,
};

use crate::support::devices::{approve_link, open_window, wait_for_offer};
use crate::support::people::make_account;
use crate::support::proxy::Proxy;
use crate::support::{Cell, Device};

const SERVER: &str = "links.test";

async fn presented_offer(core: &Core, attempt_id: &str, comparison: &str) {
    assert_eq!(
        wait_for_offer(core, attempt_id).await,
        LinkOffer::Offered {
            attempt_id: attempt_id.into(),
            account_name: "Ana".into(),
            server: SERVER.into(),
            approved_on: "Ana".into(),
            comparison: comparison.into(),
        }
    );
}

fn is_registration(request: &str) -> bool {
    request.starts_with("POST /v1/accounts ") || request.starts_with("POST /v1/devices ")
}

fn assert_no_registration(proxy: &Proxy) {
    let seen = proxy.seen.lock().unwrap();
    assert!(
        !seen.iter().any(|seen| is_registration(&seen.request)),
        "the new install must not send a registration request without consent"
    );
}

#[tokio::test]
async fn the_new_device_names_the_offering_account_before_registering() {
    let cell = Cell::start_with(&[("FLARE_SERVER", SERVER)]).await;
    let ana = make_account(&cell, "Ana").await;
    let proxy = Proxy::start(cell.port).await;
    let install = Device::new(&CellAddr {
        host: cell.addr.host.clone(),
        base: proxy.base.clone(),
    });
    let (core, _) = install.open();
    let (declined, link) = open_window(&core, "Laptop").await;
    let comparison = approve_link(&ana.core, &link).await;
    presented_offer(&core, &declined, &comparison).await;
    assert_eq!(core.account().await, AccountState::None);
    assert_eq!(core.cancel_link(&declined).await, CancelLink::Done);
    assert_eq!(core.link_state().await, LinkOffer::Idle);
    assert_eq!(
        core.confirm_link(&declined, &comparison).await,
        ConfirmLink::Invalid
    );
    assert_no_registration(&proxy);

    let (abandoned, link) = open_window(&core, "Laptop").await;
    let comparison = approve_link(&ana.core, &link).await;
    presented_offer(&core, &abandoned, &comparison).await;
    drop(core);

    let (reopened, _) = install.open();
    assert_eq!(reopened.account().await, AccountState::None);
    assert_eq!(reopened.link_state().await, LinkOffer::Idle);
    assert_eq!(
        reopened.confirm_link(&abandoned, &comparison).await,
        ConfirmLink::Invalid
    );
    assert_no_registration(&proxy);

    let (accepted, link) = open_window(&reopened, "Laptop").await;
    let comparison = approve_link(&ana.core, &link).await;
    presented_offer(&reopened, &accepted, &comparison).await;
    assert_eq!(
        reopened
            .confirm_link(&accepted, "not-the-code-on-the-old-device")
            .await,
        ConfirmLink::ComparisonMismatch,
    );
    assert_no_registration(&proxy);
    let outcome = reopened.confirm_link(&accepted, &comparison).await;
    let ConfirmLink::Linked { me } = outcome else {
        panic!("the explicitly accepted offer registers: {outcome:?}");
    };
    assert_eq!(me.name, "Ana");
    let seen = proxy.seen.lock().unwrap();
    let mut registrations = seen.iter().filter(|seen| is_registration(&seen.request));
    let added = registrations.next().expect("recorded device registration");
    assert!(added.request.starts_with("POST /v1/devices "));
    assert_eq!(added.status.split_whitespace().nth(1), Some("201"));
    assert!(added.signed);
    assert!(
        registrations.next().is_none(),
        "only the device is registered"
    );
}

#[tokio::test]
async fn a_second_offer_is_an_alarm_and_an_unknown_window_is_expired() {
    let cell = Cell::start_with(&[("FLARE_SERVER", SERVER)]).await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let install = Device::new(&cell.addr);
    let (core, _) = install.open();
    let (attempt, link) = open_window(&core, "Laptop").await;

    // Change one base32 digit without changing the host or the ID's length.
    // This cell has issued exactly one window, so the other ID cannot exist.
    let (place, fragment) = link.split_once("#w=").unwrap();
    let first = if fragment.starts_with('a') { 'b' } else { 'a' };
    let missing = format!("{place}#w={first}{}", &fragment[1..]);
    assert_eq!(
        ana.core.inspect_link(&missing).await,
        LinkInspection::Expired
    );
    assert_eq!(ana.core.offer_link(&missing).await, OfferLink::Expired);

    let comparison = approve_link(&ana.core, &link).await;
    assert_eq!(ben.core.inspect_link(&link).await, LinkInspection::Taken);
    assert_eq!(ben.core.offer_link(&link).await, OfferLink::AlreadyOffered);
    presented_offer(&core, &attempt, &comparison).await;
    assert_eq!(core.account().await, AccountState::None);
}
