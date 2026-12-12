//! Safety numbers against a real cell (ARCHITECTURE.md §4; wireframe 3.7).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{
    Contact, Contacts, MarkVerified, SafetyNumber, SafetyNumberResult, Verification,
};
use support::people::{connect, create_account, make_account};
use support::{Cell, Device, eventually};

async fn contact(core: &Core, expected: &str) -> Contact {
    eventually("contact's authenticated name", || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.name.as_deref() == Some(expected))
    })
    .await
}

async fn safety(core: &Core, id: &str) -> SafetyNumber {
    match core.safety_number(id).await {
        SafetyNumberResult::Ok { safety } => safety,
        other => panic!("missing safety number: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn both_sides_see_one_number_and_marks_stick() {
    let cell = Cell::start().await;
    let device = Device::new(&cell.addr);
    let ann = device.start();
    create_account(&ann.core, "Ann").await;
    let ben = make_account(&cell, "Ben").await;
    let (a_chat, _) = connect(&ann, &ben).await;
    let a_to_b = contact(&ann.core, "Ben").await;
    let b_to_a = contact(&ben.core, "Ann").await;
    assert_eq!(
        safety(&ann.core, &a_to_b.id).await.groups,
        safety(&ben.core, &b_to_a.id).await.groups
    );
    assert_eq!(
        ann.core.mark_verified(&a_to_b.id, None).await,
        MarkVerified::Verified
    );
    ann.stop().await;

    let (ann, _) = device.open();
    assert_eq!(
        safety(&ann, &a_to_b.id).await.verification,
        Verification::Verified
    );
    let flare_core::outcome::Messages::Ok { chat, .. } = ann.messages(&a_chat, None, None).await
    else {
        panic!("the original chat is still readable");
    };
    assert_eq!(chat.verification, Some(Verification::Verified));
    assert_eq!(
        contact(&ben.core, "Ann").await.verification,
        Verification::Unverified
    );
    assert_eq!(
        ann.unmark_verified(&a_to_b.id).await,
        MarkVerified::Unverified
    );
    assert_eq!(
        safety(&ann, &a_to_b.id).await.verification,
        Verification::Unverified
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scanned_code_must_be_theirs() {
    let cell = Cell::start().await;
    let ann = make_account(&cell, "Ann").await;
    let ben = make_account(&cell, "Ben").await;
    connect(&ann, &ben).await;
    let a_to_b = contact(&ann.core, "Ben").await;
    let b_to_a = contact(&ben.core, "Ann").await;
    let mine = ann.core.safety_payload(&a_to_b.id).await.unwrap();
    let theirs = ben.core.safety_payload(&b_to_a.id).await.unwrap();
    assert_eq!(
        ann.core.mark_verified(&a_to_b.id, Some(&mine)).await,
        MarkVerified::Mismatch
    );
    assert_eq!(
        contact(&ann.core, "Ben").await.verification,
        Verification::Unverified
    );
    assert_eq!(
        ann.core.mark_verified(&a_to_b.id, Some(&theirs)).await,
        MarkVerified::Verified
    );
    assert_eq!(
        contact(&ann.core, "Ben").await.verification,
        Verification::Verified
    );
}
