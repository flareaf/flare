//! Forgetting, retraction and expiry win over every save and pin, on every
//! device (ARCHITECTURE.md D5, D10; docs/guidelines/envelopes.md E2).

use flare_core::outcome::{
    DeleteForMe, MessageState, ReferenceKind, Retract, SetPinned, SetSaved, SetTimer,
};

use super::{arrived, refs, shelf_is};
use crate::support::people::{connect, make_account, only_chat, send};
use crate::support::{Cell, eventually};

const FORGET: &str = "Fixture to forget";
const OOPS: &str = "Fixture to retract";
const SHORT: &str = "Fixture that disappears";
/// Long enough for a loaded machine to deliver a pin before it is due.
const TIMER: u32 = 15;

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_retraction_and_expiry_end_every_reference() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    let saved = SetSaved::Ok { saved: true };
    let pinned = SetPinned::Ok { pinned: true };

    // Deleting my copy ends my save of it, and it cannot be saved again.
    send(&ben.core, &ben_chat, FORGET).await;
    let forget = arrived(&ana.core, &ana_chat, FORGET, MessageState::Received).await;
    assert_eq!(ana.core.set_saved(&ana_chat, &forget.id, true).await, saved);
    assert!(matches!(
        ana.core
            .delete_for_me(&ana_chat, std::slice::from_ref(&forget.id))
            .await,
        DeleteForMe::Deleted { count: 1 }
    ));
    assert!(refs(&ana.core, None, ReferenceKind::Saved).await.is_empty());
    assert_eq!(
        ana.core.set_saved(&ana_chat, &forget.id, true).await,
        SetSaved::Unavailable
    );

    // The author's retraction ends a save and a pin on every device.
    send(&ben.core, &ben_chat, OOPS).await;
    let oops = arrived(&ana.core, &ana_chat, OOPS, MessageState::Received).await;
    arrived(&ben.core, &ben_chat, OOPS, MessageState::Sent).await;
    assert_eq!(ana.core.set_saved(&ana_chat, &oops.id, true).await, saved);
    assert_eq!(ana.core.set_pinned(&ana_chat, &oops.id, true).await, pinned);
    shelf_is(&ben.core, &ben_chat, &[&oops.id]).await;
    assert!(matches!(
        ben.core
            .retract(&ben_chat, std::slice::from_ref(&oops.id))
            .await,
        Retract::Ok { count: 1 }
    ));
    shelf_is(&ben.core, &ben_chat, &[]).await;
    shelf_is(&ana.core, &ana_chat, &[]).await;
    assert!(refs(&ana.core, None, ReferenceKind::Saved).await.is_empty());
    assert_eq!(
        ana.core.set_pinned(&ana_chat, &oops.id, true).await,
        SetPinned::Unavailable
    );

    // A disappearing message takes its references with it when it is due.
    assert!(matches!(
        ana.core.set_timer(&ana_chat, Some(TIMER)).await,
        SetTimer::Ok { .. }
    ));
    eventually("Ben's chat has the timer", || async {
        only_chat(&ben.core)
            .await
            .filter(|chat| chat.timer == Some(TIMER))
    })
    .await;
    send(&ben.core, &ben_chat, SHORT).await;
    let short = arrived(&ana.core, &ana_chat, SHORT, MessageState::Received).await;
    assert!(short.expires_at.is_some());
    arrived(&ben.core, &ben_chat, SHORT, MessageState::Sent).await;
    assert_eq!(ana.core.set_saved(&ana_chat, &short.id, true).await, saved);
    assert_eq!(
        ana.core.set_pinned(&ana_chat, &short.id, true).await,
        pinned
    );
    shelf_is(&ben.core, &ben_chat, &[&short.id]).await;
    eventually("the due message leaves Ana's lists", || async {
        let saved = refs(&ana.core, None, ReferenceKind::Saved).await;
        let pins = refs(&ana.core, Some(&ana_chat), ReferenceKind::Pinned).await;
        (saved.is_empty() && pins.is_empty()).then_some(())
    })
    .await;
    shelf_is(&ben.core, &ben_chat, &[]).await;
    assert_eq!(
        ana.core.set_pinned(&ana_chat, &short.id, false).await,
        SetPinned::Unavailable
    );
    assert_eq!(
        ana.core.set_saved(&ana_chat, &short.id, true).await,
        SetSaved::Unavailable
    );
}
