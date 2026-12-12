//! A request is bound to the saved draft revision it was chosen in, a
//! cancel stays effective until the commit's transaction holds the
//! snapshot, and suspension stops a request before its GET
//! (docs/guidelines/release.md R9; docs/guidelines/envelopes.md E11).

use std::sync::Arc;

use flare_core::outcome::CommitDraft;
use flare_core::previews::{CancelPreview, GeneratePreview, PreviewCommit, PreviewRefusal};
use tokio::sync::Notify;

use super::support::people::connect;
use super::support::{Cell, eventually};
use super::{PAGE, Recording, prepare, previews_on, store, timeline};

#[tokio::test]
async fn a_replaced_draft_never_fetches_or_sends_its_card() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (to_bob, _) = connect(&alice, &bob).await;
    let sender = Recording::new();
    let text = format!("Read {PAGE}");
    let first = store(&alice.core, &to_bob, 0, &text).await;

    // A stale revision is refused at once.
    assert_eq!(
        alice
            .core
            .prepare_link_preview(&to_bob, &text, None, first + 1, 0)
            .await,
        flare_core::previews::PreparePreview::Stale
    );
    // Replaced after the choice: the confirmed request looks nothing up.
    let request_id = prepare(&alice.core, &to_bob, first, &text, 0).await;
    let second = store(&alice.core, &to_bob, first, &format!("{text} now")).await;
    assert_eq!(
        alice
            .core
            .generate_link_preview(&request_id, sender.as_ref(), |_| async { true })
            .await,
        GeneratePreview::Expired
    );
    assert_eq!(sender.counts(), (0, 0));

    // The same words written again are a new revision: the ready card of the
    // earlier one never rides it.
    let third = store(&alice.core, &to_bob, second, &text).await;
    let request_id = prepare(&alice.core, &to_bob, third, &text, 0).await;
    let GeneratePreview::Ready { handle, .. } = alice
        .core
        .generate_link_preview(&request_id, sender.as_ref(), |_| async { true })
        .await
    else {
        panic!("a ready snapshot");
    };
    let fourth = store(&alice.core, &to_bob, third, &text).await;
    assert_ne!(fourth, third);
    assert_eq!(
        alice
            .core
            .commit_draft_preview(&to_bob, fourth, &handle)
            .await,
        PreviewCommit::Preview(PreviewRefusal::PreviewUnavailable)
    );
    assert!(
        timeline(&alice.core, &to_bob)
            .await
            .iter()
            .all(|m| m.text != text)
    );
}

#[tokio::test]
async fn a_cancel_before_the_commit_sends_nothing_with_the_card() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (to_bob, _) = connect(&alice, &bob).await;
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
    assert_eq!(
        alice.core.cancel_link_preview(&handle).await,
        CancelPreview::Ok
    );
    assert_eq!(
        alice
            .core
            .commit_draft_preview(&to_bob, revision, &handle)
            .await,
        PreviewCommit::Preview(PreviewRefusal::PreviewUnavailable)
    );
    assert!(
        timeline(&alice.core, &to_bob)
            .await
            .iter()
            .all(|m| m.text != text)
    );
    // The draft stays and goes as text, once.
    assert!(matches!(
        alice.core.commit_chat_draft(&to_bob, revision).await,
        CommitDraft::Queued { .. }
    ));
}

#[tokio::test]
async fn suspension_stops_a_request_before_its_get() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (to_bob, _) = connect(&alice, &bob).await;
    let text = format!("Read {PAGE}");
    let revision = store(&alice.core, &to_bob, 0, &text).await;
    let hold = Arc::new(Notify::new());
    let slow = Recording::held(Arc::clone(&hold));
    let request_id = prepare(&alice.core, &to_bob, revision, &text, 0).await;
    let core = alice.core.clone();
    let network = Arc::clone(&slow);
    let pending = tokio::spawn(async move {
        core.generate_link_preview(&request_id, network.as_ref(), |_| async { true })
            .await
    });
    eventually("the request is in flight", || async {
        (slow.counts().0 == 1).then_some(())
    })
    .await;
    alice.core.pause().await;
    hold.notify_one();
    assert_eq!(
        pending.await.expect("the request ends"),
        GeneratePreview::Expired
    );
    assert_eq!(slow.counts().1, 0);
    alice.core.resume();
}

#[tokio::test]
async fn a_draft_write_during_the_connection_ends_the_request() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (to_bob, _) = connect(&alice, &bob).await;
    let text = format!("Read {PAGE}");
    let revision = store(&alice.core, &to_bob, 0, &text).await;
    let hold = Arc::new(Notify::new());
    let slow = Recording::held(Arc::clone(&hold));
    let request_id = prepare(&alice.core, &to_bob, revision, &text, 0).await;
    let core = alice.core.clone();
    let network = Arc::clone(&slow);
    let pending = tokio::spawn(async move {
        core.generate_link_preview(&request_id, network.as_ref(), |_| async { true })
            .await
    });
    eventually("the request is connecting", || async {
        (slow.counts().0 == 1).then_some(())
    })
    .await;
    // The same words saved again, as a reply-only change does: a new
    // revision, so the request ends before its GET and publishes nothing.
    let newer = store(&alice.core, &to_bob, revision, &text).await;
    assert_ne!(newer, revision);
    hold.notify_one();
    assert_eq!(
        pending.await.expect("the request ends"),
        GeneratePreview::Expired
    );
    assert_eq!(slow.counts().1, 0);
    assert!(matches!(
        alice.core.commit_chat_draft(&to_bob, newer).await,
        CommitDraft::Queued { .. }
    ));
}
