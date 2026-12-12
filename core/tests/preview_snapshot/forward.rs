//! A forward is a fresh copy of the readable words: a sender-approved
//! snapshot never travels with it (docs/guidelines/envelopes.md E11;
//! docs/guidelines/release.md R9).

use flare_core::outcome::{CommitDraft, Forward};
use flare_core::previews::{GeneratePreview, PreviewCards, PreviewCommit};

use super::support::people::connect;
use super::support::{Cell, eventually};
use super::{PAGE, Recording, cards, prepare, previews_on, store, timeline};

#[tokio::test]
async fn a_forward_never_carries_the_snapshot() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (to_bob, from_alice) = connect(&alice, &bob).await;
    let sender = Recording::new();
    let text = format!("Read {PAGE}");
    let revision = store(&alice.core, &to_bob, 0, &text).await;
    let request_id = prepare(&alice.core, &to_bob, revision, &text, 0).await;
    let GeneratePreview::Ready { handle, .. } = alice
        .core
        .generate_link_preview(&request_id, sender.as_ref(), |_| async { true })
        .await
    else {
        panic!("a ready snapshot");
    };
    let PreviewCommit::Draft(CommitDraft::Queued { message, .. }) = alice
        .core
        .commit_draft_preview(&to_bob, revision, &handle)
        .await
    else {
        panic!("sent with its snapshot");
    };
    let original = message.id;
    eventually("Bob has the card", || async {
        match cards(&bob.core, &from_alice, std::slice::from_ref(&original)).await {
            PreviewCards::Ok { cards } if cards.len() == 1 => Some(()),
            _ => None,
        }
    })
    .await;

    // Bob forwards it on: a fresh copy of the words, never the card.
    let carol = previews_on(&cell, "Carol").await;
    let (to_carol, from_bob) = connect(&bob, &carol).await;
    let sent = bob
        .core
        .forward(&from_alice, &original, std::slice::from_ref(&to_carol))
        .await;
    assert_eq!(sent, Forward::Sent { count: 1 });
    let copy = eventually("Carol has the forwarded copy", || async {
        timeline(&carol.core, &from_bob)
            .await
            .into_iter()
            .find(|received| received.forwarded && received.text == text)
    })
    .await;
    let ids = [copy.id.clone()];
    assert_eq!(
        cards(&carol.core, &from_bob, &ids).await,
        PreviewCards::Ok { cards: Vec::new() }
    );
    assert_eq!(
        cards(&bob.core, &to_carol, &ids).await,
        PreviewCards::Ok { cards: Vec::new() }
    );
    assert_eq!(sender.counts(), (1, 1));
}
