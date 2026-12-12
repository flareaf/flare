//! An accepted commit settles from the stored answer or ordered local echo
//! (docs/guidelines/delivery.md D2, D9, D15–D17).

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_commit_answer_replays_the_same_commit_without_a_drain() {
    let (fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    fixture.reset_trace();
    *fixture.proxy.lose.lock().unwrap() = Some("POST /v1/groups/".to_owned());
    assert_eq!(ana.update_keys(&chat).await, UpdateKeys::Queued);
    assert!(ana.sending(&chat).await, "no response to settle yet");
    assert_eq!(statuses(&fixture.updates()), [200]);
    assert!(fixture.updates()[0].lost);
    send(&ana, &chat, "the same update won").await;
    drop(ana);

    let ana = fixture.ana.start();
    received(&ben.core, &ben_chat, "the same update won").await;
    flushed(&ana.core, &chat).await;
    assert_eq!(statuses(&fixture.updates()), [200, 200]);
    assert!(fixture.drains().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_ordered_echo_settles_a_winner_older_than_the_cells_previous_token() {
    let (fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    fixture.reset_trace();
    *fixture.proxy.lose.lock().unwrap() = Some("POST /v1/groups/".to_owned());
    assert_eq!(ana.update_keys(&chat).await, UpdateKeys::Queued);
    assert!(ana.sending(&chat).await);
    assert!(fixture.updates()[0].lost);
    // The other member advances once more before Ana can read either
    // commit. The kept answer can no longer be fetched with her old token.
    updated(&ben.core, &ben_chat).await;
    send(&ana, &chat, "the ordered echo caught up").await;
    drop(ana);

    let ana = fixture.ana.start();
    received(&ben.core, &ben_chat, "the ordered echo caught up").await;
    flushed(&ana.core, &chat).await;
    assert_eq!(statuses(&fixture.updates()), [200, 401]);
    assert_eq!(statuses(&fixture.drains()), [200]);
}
