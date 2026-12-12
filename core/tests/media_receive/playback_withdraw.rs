//! What ends a Play from outside it (docs/guidelines/app.md F6, F8;
//! envelopes.md E12; delivery.md D13): clearing the chat's media withdraws
//! its demand and its continuation, bound or not; a row rebound under the
//! same digest never gets a lease from the old writer; no number of
//! unknown ids ends the open attempt; and a whole copy continues as
//! itself.

use std::time::Duration;

use flare_core::outcome::{
    AttachmentState, BeginVideoPlayback, ClearMedia, DownloadAttachment, EndVideoPlayback,
    PlaybackRead,
};
use rusqlite::OpenFlags;

use super::super::fixture::{local_db, saved_row, wait_attachment};
use super::{Played, hold, movie, movie_with};
use crate::support::proxy::BlobFault;

impl Played {
    /// Clear the chat's media on a thread of its own, so a clear that never
    /// ends fails this test instead of hanging it.
    async fn clear(&self) {
        let (core, chat) = (self.core().clone(), self.pair.to.clone());
        let (done, cleared) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = done.send(runtime.block_on(core.clear_chat_media(&chat)));
        });
        let cleared = tokio::time::timeout(Duration::from_secs(10), cleared).await;
        assert!(matches!(
            cleared.expect("the clear ends").unwrap(),
            ClearMedia::Cleared { .. }
        ));
    }

    fn bound(&self) -> Option<String> {
        local_db(&self.pair.receiver, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .query_row(
                "SELECT transfer_id FROM attachments
                 WHERE chat_id = ?1 AND message_id = ?2 AND idx = 0",
                (&self.pair.to, &self.id),
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[tokio::test]
async fn progressive_clear_withdraws_a_live_play() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![BlobFault::Pass, held]).await;
    let core = played.core();
    let lease = played.begin("a1").await;
    arrived.notified().await;
    // Cleared while group 1 is held, with no End from the player.
    played.clear().await;
    assert!(!played.demanded());
    assert_eq!(core.read_playback(&lease, 0, 9).await, PlaybackRead::Gone);
    assert_eq!(
        core.continue_video_playback("a1").await,
        DownloadAttachment::Gone
    );
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(800)).await;
    // Nothing binds the erased clip again, and nothing is signed for it.
    assert_eq!(played.state().await, (AttachmentState::Remote, true));
    assert_eq!(played.bound(), None);
    assert_eq!(played.signed_reads(), 0);
}

#[tokio::test]
async fn progressive_clear_withdraws_an_unbound_play() {
    // Not an MP4: the Play goes whole at once, its row never bound.
    let played = Played::kind("video/webm", movie(), Vec::new()).await;
    assert_eq!(played.try_begin("a1").await, BeginVideoPlayback::Fallback);
    assert_eq!(played.bound(), None);
    played.clear().await;
    let core = played.core();
    assert_eq!(
        core.continue_video_playback("a1").await,
        DownloadAttachment::Gone
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(played.state().await, (AttachmentState::Remote, true));
    assert_eq!(played.bound(), None);
}

#[tokio::test]
async fn progressive_rebound_row_gets_no_lease_from_the_old_writer() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![held]).await;
    let (core, to, id) = (
        played.core().clone(),
        played.pair.to.clone(),
        played.id.clone(),
    );
    let begin = tokio::spawn(async move { core.begin_video_playback(&to, &id, 0, "a1").await });
    arrived.notified().await;
    // While the writer's group 0 is held, the row names another copy of
    // the same pointer.
    let old = saved_row(&played.pair.receiver, &played.pair.to, &played.id, 0)
        .path
        .unwrap();
    let rebound = old.with_file_name("rebound.sealed");
    local_db(&played.pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .execute(
            "UPDATE attachments SET transfer_id = 'rebound', local_path = ?3
             WHERE chat_id = ?1 AND message_id = ?2 AND idx = 0",
            (&played.pair.to, &played.id, rebound.to_str().unwrap()),
        )
        .unwrap();
    release.notify_one();
    let answer = tokio::time::timeout(Duration::from_secs(10), begin).await;
    let answer = answer.unwrap().unwrap();
    assert!(
        !matches!(answer, BeginVideoPlayback::Streaming { .. }),
        "no lease over another copy: {answer:?}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(played.state().await.0, AttachmentState::Failed);
}

#[tokio::test]
async fn progressive_unknown_ids_never_end_the_open_play() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![BlobFault::Pass, held]).await;
    let core = played.core();
    let lease = played.begin("a1").await;
    arrived.notified().await;
    for unknown in 0..40 {
        assert_eq!(
            core.end_video_playback(&format!("x{unknown}")).await,
            EndVideoPlayback::Gone
        );
    }
    assert!(played.demanded());
    assert_eq!(
        core.read_playback(&lease, 0, 9).await,
        PlaybackRead::Bytes(played.golden[..10].to_vec())
    );
    assert_eq!(core.end_video_playback("a1").await, EndVideoPlayback::Ended);
    release.notify_one();
}

#[tokio::test]
async fn progressive_whole_copy_continues_as_itself() {
    let played = Played::with(movie_with(true), Vec::new()).await;
    let core = played.core();
    assert_eq!(
        core.download_attachment(&played.pair.to, &played.id, 0)
            .await,
        DownloadAttachment::Queued
    );
    wait_attachment(
        core,
        &played.pair.to,
        &played.id,
        0,
        AttachmentState::Cached,
    )
    .await;
    // A decoder error on the whole copy: the same row's copy is still it.
    assert_eq!(played.try_begin("a1").await, BeginVideoPlayback::Cached);
    assert_eq!(
        core.continue_video_playback("a1").await,
        DownloadAttachment::Cached
    );
    // Once cleared, the same switch finds nothing to play and fetches
    // nothing.
    assert_eq!(played.try_begin("a2").await, BeginVideoPlayback::Cached);
    played.clear().await;
    assert_eq!(
        core.continue_video_playback("a2").await,
        DownloadAttachment::Gone
    );
    assert_eq!(played.state().await, (AttachmentState::Remote, true));
}
