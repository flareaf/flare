//! Existing members introduce themselves to a newly joined peer inside MLS
//! (ARCHITECTURE.md §4, §7; docs/guidelines/envelopes.md E1; wireframe 4.4).

use super::*;
use support::people::make_account;

#[tokio::test]
async fn an_existing_peer_is_named_to_a_late_joiner() {
    let cell = Cell::start().await;
    let ann = make_account(&cell, "Ann").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    connect(&ann, &ben).await;
    connect(&ann, &cy).await;
    let ben_id = reachable(&ann.core, "Ben").await;
    let cy_id = reachable(&ann.core, "Cy").await;
    let ann_group = create(&ann.core, "Later arrival", &[ben_id], false).await;
    let ben_group = joined(&ben.core, "Later arrival", 2).await.id;
    assert_eq!(
        ann.core.add_members(&ann_group, &[cy_id]).await,
        GroupChange::Done
    );
    let cy_group = joined(&cy.core, "Later arrival", 3).await.id;
    member_named(&cy.core, &cy_group, "Ben").await;

    send(&ben.core, &ben_group, "hello new member").await;
    has_message(
        &cy.core,
        &cy_group,
        "hello new member",
        MessageState::Received,
    )
    .await;
    assert!(timeline(&cy.core, &cy_group).await.into_iter().any(|msg| {
        msg.text == "hello new member"
            && msg
                .sender
                .is_some_and(|sender| sender.name.as_deref() == Some("Ben"))
    }));
}
