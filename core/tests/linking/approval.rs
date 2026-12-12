//! A journal for the same joining key is not proof that this device's
//! offer won. Only the installed device's exact authenticated receipt
//! can settle it after the window ends (D12; envelopes.md E1/E3).

use flare_core::outcome::{ConfirmLink, Event, Notices, OfferLink};
use flare_core::secrets::SecretStore;
use rusqlite::Connection;

use crate::support::{
    Cell, Device,
    devices::{approve_link, link_install, open_window, wait_for_offer},
    eventually,
    people::make_account,
    proxy::{BlobFault, Proxy},
};

#[tokio::test]
async fn a_losing_approver_does_not_announce_the_winners_enrolled_device() {
    let cell = Cell::start().await;
    let phone = make_account(&cell, "Phone").await;
    let mut laptop = Device::new(&cell.addr);
    link_install(&laptop, &phone, "Laptop").await;
    let laptop_running = laptop.start();
    eventually("the first link has been admitted", || async {
        phone
            .events
            .lock()
            .unwrap()
            .contains(&Event::DevicesChanged)
            .then_some(())
    })
    .await;
    laptop_running.stop().await;

    let tablet = Device::new(&cell.addr);
    let (joining, _) = tablet.open();
    let (attempt, link) = open_window(&joining, "Tablet").await;
    let proxy = Proxy::start(cell.port).await;
    laptop.addr.base.clone_from(&proxy.base);
    let (loser, _) = laptop.open();
    // The laptop journals its exact approval while this window is still
    // empty. Its request does not reach the cell, and the phone wins.
    proxy.fault(
        "PUT /v1/link-windows/",
        BlobFault::Refuse {
            status: 503,
            code: "busy",
            retry_after: None,
            after_forward: false,
        },
    );
    let relabeled = link.replace("&n=Tablet&", "&n=Not%20the%20accepted%20label&");
    assert_eq!(loser.offer_link(&relabeled).await, OfferLink::Failed);
    assert_eq!(approval(&laptop), (false, false, false, false));
    drop(loser);

    let comparison = approve_link(&phone.core, &link).await;
    wait_for_offer(&joining, &attempt).await;
    assert!(matches!(
        joining.confirm_link(&attempt, &comparison).await,
        ConfirmLink::Linked { .. }
    ));
    drop(joining);
    rusqlite::Connection::open(cell.database())
        .unwrap()
        .execute("UPDATE link_windows SET expires_at = unixepoch() - 1", [])
        .unwrap();
    let _tablet = tablet.start();
    laptop.addr.base.clone_from(&cell.addr.base);
    let non_approver = laptop.start();
    let winner = eventually("the notice names the device that actually won", || async {
        let Notices::Ok { notices } = non_approver.core.notices().await else {
            return None;
        };
        notices.into_iter().find(|notice| notice.name == "Tablet")
    })
    .await;
    assert_eq!(winner.approved_on, "Phone");
    eventually(
        "expired losing offer keeps its unsettled digest but not its ciphertext",
        || async {
            let (empty, offered, received, notified) = approval(&laptop);
            (empty && !offered && !received && !notified).then_some(())
        },
    )
    .await;
    assert_eq!(phone.core.notices().await, Notices::Ok { notices: vec![] });
}

fn approval(install: &Device) -> (bool, bool, bool, bool) {
    let secret = zeroize::Zeroizing::new(install.secrets.get("account").unwrap().unwrap());
    let key = secret[1..33]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let store = Connection::open(install.dir.path().join("flare.db")).unwrap();
    store
        .execute_batch(&format!("PRAGMA key = \"x'{key}'\";"))
        .unwrap();
    store
        .query_row(
            "SELECT length(sealed) = 0, offered, received, notified FROM link_approvals",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
}
