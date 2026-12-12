//! Link installs through a real cell with distinct keys and local stores
//! (ARCHITECTURE.md D5, D12; docs/guidelines/keys.md K8).

use flare_core::Core;
use flare_core::outcome::{
    Chats, ConfirmLink, DeviceOs, LinkInspection, LinkOffer, OfferLink, OpenLink,
};

use super::{Cell, Device, Running, eventually};

pub async fn open_window(core: &Core, name: &str) -> (String, String) {
    match core.open_link_window(name).await {
        OpenLink::Open {
            attempt_id, link, ..
        } => (attempt_id, link),
        other => panic!("could not open {name}'s link window: {other:?}"),
    }
}

pub async fn approve_link(core: &Core, link: &str) -> String {
    eventually("the existing device approves the link", || async {
        match core.offer_link(link).await {
            OfferLink::Offered { comparison } => Some(comparison),
            OfferLink::Busy | OfferLink::ReachNotReady => None,
            other => panic!("could not approve the link: {other:?}"),
        }
    })
    .await
}

pub async fn wait_for_offer(core: &Core, attempt_id: &str) -> LinkOffer {
    eventually("the new device opens the approved offer", || async {
        match core.wait_link_offer(attempt_id).await {
            offer @ LinkOffer::Offered { .. } => Some(offer),
            LinkOffer::Waiting { .. } => None,
            other => panic!("could not receive the link offer: {other:?}"),
        }
    })
    .await
}

/// Enroll but leave the mailbox stopped, so a journey controls when it drains.
pub async fn link_install(install: &Device, existing: &Running, name: &str) {
    let (core, _) = install.open();
    let (attempt_id, link) = open_window(&core, name).await;
    let inspected = existing.core.inspect_link(&link).await;
    assert!(
        matches!(&inspected, LinkInspection::Device { name: seen, os, asked_seconds }
            if seen == name && *os == DeviceOs::this() && *asked_seconds < 600),
        "{inspected:?}"
    );
    let comparison = approve_link(&existing.core, &link).await;
    wait_for_offer(&core, &attempt_id).await;
    let outcome = core.confirm_link(&attempt_id, &comparison).await;
    assert!(matches!(outcome, ConfirmLink::Linked { .. }), "{outcome:?}");
}

/// Enroll and start a sibling; wait for its public chat list to converge.
pub async fn link_device(cell: &Cell, existing: &Running, name: &str) -> Running {
    let Chats::Ok { chats } = existing.core.chats().await else {
        panic!("the approving device lists its chats");
    };
    let count = chats.len();
    let install = Device::new(&cell.addr);
    link_install(&install, existing, name).await;
    let mut running = install.start();
    running.device = Some(install);
    // Chat IDs are install-local. Journeys check named conversations and
    // delivery, not equality of the two devices' local IDs.
    eventually("the linked device lists the existing chats", || async {
        match running.core.chats().await {
            Chats::Ok { chats } if chats.len() == count => Some(()),
            _ => None,
        }
    })
    .await;
    running
}
