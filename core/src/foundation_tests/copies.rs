//! The one-copy device count read from the account's own group, through
//! `Core::copies`, on both sides of an admission and a confirmed removal
//! (docs/guidelines/app.md F2, F6; envelopes.md E2). A Flare Mirror links
//! as an ordinary sibling device, so the sibling here stands for one too.

use super::own_group::admit;
use super::{Cell, Registered};
use crate::Core;
use crate::device_book::{Devices, RemoveDevice};
use crate::outcome::{Copies, DismissNudge};
use crate::support::eventually;

async fn devices(core: &Core) -> Option<u32> {
    match core.copies().await {
        Copies::Ok { devices, .. } => devices,
        Copies::Failed => panic!("copies failed"),
    }
}

#[tokio::test]
async fn a_second_registered_device_makes_two_copies() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    assert_eq!(devices(&ana.core).await, Some(1));
    let laptop = Registered::sibling(&cell, &ana).await;
    // The laptop knows its account's group before a Welcome lets it count it.
    assert_eq!(devices(&laptop.core).await, None);
    admit(&ana.core, &laptop.core).await;
    assert_eq!(devices(&ana.core).await, Some(2));
    assert_eq!(devices(&laptop.core).await, Some(2));

    assert_eq!(ana.core.dismiss_copies_nudge().await, DismissNudge::Ok);
    assert!(matches!(
        ana.core.copies().await,
        Copies::Ok {
            dismissals: 1,
            dismissed_at: Some(_),
            ..
        }
    ));
}

#[tokio::test]
async fn a_confirmed_removal_leaves_one_copy() {
    let cell = Cell::start().await;
    let ana = Registered::original(&cell, "Ana", false).await;
    let laptop = Registered::sibling(&cell, &ana).await;
    admit(&ana.core, &laptop.core).await;
    let Devices::Ok { devices: rows } = ana.core.devices().await else {
        panic!("devices failed");
    };
    let target = rows
        .iter()
        .find(|row| !row.this_device)
        .map(|row| row.device_id.clone())
        .unwrap();
    assert!(matches!(
        ana.core.remove_device(&target).await,
        RemoveDevice::Removing | RemoveDevice::Removed
    ));
    // The removed laptop loses its mailbox with its credential, so only the
    // remaining device's count is asserted.
    eventually("the removal is confirmed", || async {
        let _ = ana.core.flush().await;
        let _ = ana.core.drain().await;
        (devices(&ana.core).await == Some(1)).then_some(())
    })
    .await;
}
