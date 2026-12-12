//! The receipt a progressive transfer owes its relay (docs/guidelines/
//! delivery.md D12–D13; envelopes.md E12): every build pays one it owes,
//! a transfer that began token-only resumes token-only, no copy is paid
//! for after it was cleared, and a receipt outlives a crash between the
//! rename and its settlement.

use flare_core::outcome::{AttachmentState, DownloadAttachment};
use rusqlite::OpenFlags;

use super::fixture::{FILE, Pair, Part, Trace, local_db, payload, wait_attachment, wait_received};
use crate::support::eventually;
use crate::support::proxy::Proxy;

/// Reads of one blob so far, signed or by token, and their ranges.
pub(super) fn reads(proxy: &Proxy, blob_id: &str, signed: bool) -> Vec<Option<String>> {
    let path = format!("GET /v1/blobs/{blob_id}");
    proxy
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.request.starts_with(&path) && seen.signed == signed)
        .map(|seen| seen.range.clone())
        .collect()
}

/// Signed reads of one blob so far, and their ranges.
pub(super) fn signed(proxy: &Proxy, blob_id: &str) -> Vec<Option<String>> {
    reads(proxy, blob_id, true)
}

pub(super) fn tail(plain_len: u64) -> Option<String> {
    let total = flare_core::blob::padme::sealed_len(plain_len);
    Some(format!("bytes={}-{}", total - 1, total - 1))
}

pub(super) fn receipts(pair: &Pair) -> i64 {
    local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .query_row("SELECT count(*) FROM progressive_reads", [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// D13 after a rollback: a receipt a progressive build left payable is
/// paid by any build, once, with the final byte's signed read.
#[tokio::test]
async fn a_stranded_receipt_is_drained_in_every_build() {
    let (pair, proxy) = Pair::traced("relay", Trace::Receiver).await;
    let bytes = payload(200_000);
    let id = pair
        .send(&[Part::named("notes.bin", FILE, &bytes)], "")
        .await;
    wait_received(&pair.ben.core, &pair.to, &id).await;
    let core = &pair.ben.core;
    // Queued, or already fetched by the automatic policy.
    let _ = core.download_attachment(&pair.to, &id, 0).await;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let blob_id = super::fixture::saved_row(&pair.sender, &pair.from, &id, 0).blob_id;
    let before = signed(&proxy, &blob_id).len();
    // The rehearsal build settled this copy and stopped before paying.
    core.pause().await;
    local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .execute(
            "INSERT INTO progressive_reads
                 (chat_id, message_id, idx, digest, due_at, attempts, transfer_id, payable)
             SELECT chat_id, message_id, idx, digest, 0, 0, transfer_id, 1 FROM attachments
             WHERE (chat_id, message_id, idx) = (?1, ?2, 0)",
            (&pair.to, &id),
        )
        .unwrap();
    core.resume();
    eventually("the stranded receipt is paid", || async {
        (receipts(&pair) == 0).then_some(())
    })
    .await;
    let reads = signed(&proxy, &blob_id);
    assert_eq!(reads[before..], [tail(bytes.len() as u64)]);
}

/// D13 after a rollback: a token-only part that already holds every
/// sealed byte is checked on disk and read from nowhere, so it keeps its
/// receipt, which is paid once its copy settles.
#[tokio::test]
async fn a_whole_part_recovered_from_disk_keeps_its_receipt() {
    let (pair, proxy) = Pair::traced("relay", Trace::Receiver).await;
    let bytes = payload(200_000);
    let id = pair
        .send(&[Part::named("notes.bin", FILE, &bytes)], "")
        .await;
    wait_received(&pair.ben.core, &pair.to, &id).await;
    let core = &pair.ben.core;
    let _ = core.download_attachment(&pair.to, &id, 0).await;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let blob_id = super::fixture::saved_row(&pair.sender, &pair.from, &id, 0).blob_id;
    let path = super::fixture::saved_row(&pair.receiver, &pair.to, &id, 0)
        .path
        .unwrap();
    // A token-only transfer held every byte and stopped before its rename.
    core.pause().await;
    std::fs::rename(&path, path.with_extension("sealed.part")).unwrap();
    let db = local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE);
    db.execute(
        "UPDATE attachments SET state = 'downloading', wanted = 1
         WHERE (chat_id, message_id, idx) = (?1, ?2, 0)",
        (&pair.to, &id),
    )
    .unwrap();
    db.execute(
        "INSERT INTO progressive_reads
             (chat_id, message_id, idx, digest, due_at, attempts, transfer_id, payable)
         SELECT chat_id, message_id, idx, digest, 0, 0, transfer_id, 0 FROM attachments
         WHERE (chat_id, message_id, idx) = (?1, ?2, 0)",
        (&pair.to, &id),
    )
    .unwrap();
    drop(db);
    let (signed_before, token_before) = (
        signed(&proxy, &blob_id).len(),
        reads(&proxy, &blob_id, false).len(),
    );
    core.resume();
    assert_eq!(
        core.download_attachment(&pair.to, &id, 0).await,
        DownloadAttachment::Queued
    );
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    eventually("the kept receipt is paid", || async {
        (receipts(&pair) == 0).then_some(())
    })
    .await;
    // Nothing read the blob again but the receipt's final byte.
    assert_eq!(
        signed(&proxy, &blob_id)[signed_before..],
        [tail(bytes.len() as u64)]
    );
    assert_eq!(reads(&proxy, &blob_id, false).len(), token_before);
}

#[cfg(feature = "progressive-video")]
mod progressive {
    use std::sync::Arc;
    use std::time::Duration;

    use flare_core::outcome::{AttachmentState, ClearMedia, DownloadAttachment};
    use rusqlite::OpenFlags;
    use tokio::sync::Notify;

    use super::super::fixture::{Part, VIDEO, local_db, saved_row, wait_attachment, wait_received};
    use super::super::progressive::{hold, movie, received};
    use super::{reads, receipts, signed, tail};
    use crate::support::eventually;
    use crate::support::proxy::BlobFault;

    /// E12: a transfer refused mid-group (503) is retried with no Play
    /// asking, and resumes token-only: no signed read before the copy is
    /// durable, then exactly the final byte's.
    #[tokio::test]
    async fn progressive_retry_resumes_token_only() {
        let played = received().await;
        let core = &played.pair.ben.core;
        played.blob_faults(vec![
            BlobFault::Pass,
            BlobFault::Refuse {
                status: 503,
                code: "blob_store_refused",
                retry_after: Some(1),
                after_forward: false,
            },
        ]);
        let lease = played.begin().await;
        // An explicit want keeps the row due once the Play is gone.
        assert_eq!(
            core.download_attachment(&played.pair.to, &played.id, 0)
                .await,
            DownloadAttachment::Queued
        );
        core.end_video_playback(&lease).await;
        wait_attachment(
            core,
            &played.pair.to,
            &played.id,
            0,
            AttachmentState::Cached,
        )
        .await;
        let golden = played.golden.len() as u64;
        eventually("the final byte is read once, signed", || async {
            (!played.signed_reads().is_empty()).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(played.signed_reads(), [tail(golden)]);
        let source = core
            .media_source(&played.pair.to, &played.id, 0)
            .await
            .unwrap();
        assert_eq!(
            source.read_range(0, source.plain_len - 1).unwrap(),
            played.golden
        );
    }

    /// D13: a copy cleared while an earlier receipt's read stalls is never
    /// paid for; the payer checks each receipt just before signing it.
    #[tokio::test]
    async fn clearing_a_later_copy_while_a_receipt_stalls_never_pays_it() {
        let first = received().await;
        let pair = &first.pair;
        let core = &pair.ben.core;
        let mut other = movie();
        *other.last_mut().unwrap() ^= 1;
        let second = pair
            .send(&[Part::named("bay.mp4", VIDEO, &other)], "")
            .await;
        wait_received(core, &pair.to, &second).await;
        let second_blob = saved_row(&pair.sender, &pair.from, &second, 0).blob_id;
        // The first copy settles; its final byte's read stalls at the relay.
        let (arrived, release, held) = hold();
        first.blob_faults(vec![
            BlobFault::Pass,
            BlobFault::Pass,
            BlobFault::Pass,
            held,
        ]);
        let lease = first.begin().await;
        arrived.notified().await;
        core.end_video_playback(&lease).await;
        // The second copy settles behind it, payable, and is then cleared.
        let lease = play(core, &pair.to, &second).await;
        wait_attachment(core, &pair.to, &second, 0, AttachmentState::Cached).await;
        core.end_video_playback(&lease).await;
        assert!(matches!(
            core.clear_chat_media(&pair.to).await,
            ClearMedia::Cleared { .. }
        ));
        release.notify_one();
        eventually("no receipt is left", || async {
            (receipts(pair) == 0).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(signed(&first.proxy, &second_blob).is_empty());
    }

    /// D13: the receipt's own copy is cleared while its signed read waits
    /// at the relay, which then refuses it (401). The retry with a fresh
    /// nonce is checked again before it is sent, and never goes.
    #[tokio::test]
    async fn clearing_the_chosen_copy_at_dispatch_never_pays_it() {
        let played = received().await;
        let pair = &played.pair;
        let core = &pair.ben.core;
        let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        played.blob_faults(vec![
            BlobFault::Pass,
            BlobFault::Pass,
            BlobFault::Pass,
            BlobFault::HoldRefuse {
                arrived: Arc::clone(&arrived),
                release: Arc::clone(&release),
                status: 401,
                code: "unauthorized",
            },
        ]);
        let lease = played.begin().await;
        arrived.notified().await;
        core.end_video_playback(&lease).await;
        assert!(matches!(
            core.clear_chat_media(&pair.to).await,
            ClearMedia::Cleared { .. }
        ));
        release.notify_one();
        eventually("the cleared copy's receipt is dropped", || async {
            (receipts(pair) == 0).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        // The refused read only: no retry was signed for the cleared copy.
        assert_eq!(played.signed_reads(), [tail(played.golden.len() as u64)]);
    }

    /// Contract C: a playback-only transfer whose Play ended before it
    /// settled is neither cached nor counted, and owes nothing.
    #[tokio::test]
    async fn a_play_ended_before_settlement_never_counts() {
        let played = received().await;
        let pair = &played.pair;
        let core = &pair.ben.core;
        let (arrived, release, held) = hold();
        played.blob_faults(vec![BlobFault::Pass, BlobFault::Pass, held]);
        let lease = played.begin().await;
        arrived.notified().await;
        core.end_video_playback(&lease).await;
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        let state: String = local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .query_row(
                "SELECT state FROM attachments WHERE (chat_id, message_id, idx) = (?1, ?2, 0)",
                (&pair.to, &played.id),
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(state, "cached");
        assert!(core.media_source(&pair.to, &played.id, 0).await.is_none());
        assert!(played.signed_reads().is_empty());
        assert!(!played.counted());
    }

    async fn play(core: &flare_core::Core, chat: &str, id: &str) -> String {
        match core.begin_video_playback(chat, id, 0, "a2").await {
            flare_core::outcome::BeginVideoPlayback::Streaming { playback_id, .. } => playback_id,
            other => panic!("expected a lease, got {other:?}"),
        }
    }

    /// D13: the process stops after the rename and before the commit that
    /// settles the copy. The receipt survives startup, becomes payable as
    /// recovery settles the copy, and is paid once.
    #[tokio::test]
    async fn a_crash_between_rename_and_settlement_keeps_the_receipt() {
        let played = received().await;
        let pair = &played.pair;
        let core = &pair.ben.core;
        let (arrived, _release, held) = hold();
        played.blob_faults(vec![
            BlobFault::Pass,
            BlobFault::Pass,
            BlobFault::Pass,
            held,
        ]);
        let lease = played.begin().await;
        arrived.notified().await;
        core.end_video_playback(&lease).await;
        core.pause().await;
        // Roll the commit back: the renamed copy is there, the row is not
        // settled and its receipt not yet payable.
        let db = local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE);
        db.execute(
            "UPDATE attachments SET state = 'downloading', wanted = 1
             WHERE (chat_id, message_id, idx) = (?1, ?2, 0)",
            (&pair.to, &played.id),
        )
        .unwrap();
        db.execute("UPDATE progressive_reads SET payable = 0", [])
            .unwrap();
        drop(db);
        assert_eq!(receipts(pair), 1);
        let token_reads = reads(&played.proxy, &played.blob_id, false).len();
        core.resume();
        // Startup scans the cache rows again; a want stands in for it.
        assert_eq!(
            core.download_attachment(&pair.to, &played.id, 0).await,
            DownloadAttachment::Queued
        );
        wait_attachment(core, &pair.to, &played.id, 0, AttachmentState::Cached).await;
        eventually("the receipt is paid and counted", || async {
            (receipts(pair) == 0 && played.counted()).then_some(())
        })
        .await;
        // Recovered from the renamed copy: no group is read again, and the
        // one signed read is the final byte's.
        let golden = played.golden.len() as u64;
        assert_eq!(played.signed_reads(), [tail(golden)]);
        assert_eq!(
            reads(&played.proxy, &played.blob_id, false).len(),
            token_reads
        );
    }
}
