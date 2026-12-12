//! A pin queued before its session heard the cell's time is stamped by that
//! time before it is sealed, so every device accepts it alike
//! (docs/guidelines/envelopes.md E1; docs/guidelines/delivery.md D15).

use std::time::{SystemTime, UNIX_EPOCH};

use flare_core::outcome::{MessageState, SetPinned};

use super::{arrived, shelf_is};
use crate::support::people::{connect, create_account, make_account, send};
use crate::support::{Cell, Device, eventually};

const TARGET: &str = "Fixture pinned on a fast clock";
const AFTER: &str = "Fixture after the fast pin";
/// Further ahead than the five minutes any device accepts.
const SIX_MINUTES: u64 = 360_000;

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pin_queued_on_a_fast_clock_before_the_cell_answered_is_accepted_by_peers() {
    let cell = Cell::start().await;
    let ana_install = Device::new(&cell.addr).with_wall_ahead(SIX_MINUTES);
    let ana = ana_install.start();
    create_account(&ana.core, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    send(&ben.core, &ben_chat, TARGET).await;
    let target = arrived(&ana.core, &ana_chat, TARGET, MessageState::Received).await;

    // A fresh session that has not heard the cell yet stamps by its own
    // clock, six minutes fast.
    ana.stop().await;
    let (offline, _) = ana_install.open();
    let queued_at = now_millis();
    assert_eq!(
        offline.set_pinned(&ana_chat, &target.id, true).await,
        SetPinned::Ok { pinned: true }
    );
    drop(offline);

    let ana = ana_install.start();
    send(&ana.core, &ana_chat, AFTER).await;
    arrived(&ben.core, &ben_chat, AFTER, MessageState::Received).await;
    let theirs = shelf_is(&ben.core, &ben_chat, &[&target.id]).await;
    eventually("Ana's own pin is accepted", || async {
        (ana.core.pending_pin_sends().await == Some(0)).then_some(())
    })
    .await;
    let mine = shelf_is(&ana.core, &ana_chat, &[&target.id]).await;
    assert_eq!(theirs[0].at, mine[0].at, "one stamp on both devices");
    assert!(
        theirs[0].at >= queued_at && theirs[0].at < queued_at + SIX_MINUTES,
        "restamped by the cell's time before sealing: {}",
        theirs[0].at - queued_at
    );
    assert_eq!(
        ben.core.set_pinned(&ben_chat, &target.id, false).await,
        SetPinned::Ok { pinned: false }
    );
    shelf_is(&ana.core, &ana_chat, &[]).await;
    shelf_is(&ben.core, &ben_chat, &[]).await;
}
