//! A copy a local reread finds tampered fails for good (docs/guidelines/
//! envelopes.md E2, E12; delivery.md D13): whatever its writer meets next,
//! a passing group, a 503 to retry or a 401 that would fall back to a
//! signed read, the copy is discarded, never cached, never read with the
//! device's signature and never paid for.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use flare_core::outcome::{AttachmentState, PlaybackRead};
use tokio::sync::Notify;

use super::fixture::{saved_row, wait_attachment};
use super::progressive::received;
use super::receipts::receipts;
use crate::support::proxy::BlobFault;

/// Group 1 is held with `fault`; meanwhile one byte of the verified part
/// is flipped on disk and the lease rereads it. Then group 1 is answered.
async fn tamper_while_held(fault: impl FnOnce(Arc<Notify>, Arc<Notify>) -> BlobFault) {
    let played = received().await;
    let pair = &played.pair;
    let core = &pair.ben.core;
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    played.blob_faults(vec![
        BlobFault::Pass,
        fault(Arc::clone(&arrived), Arc::clone(&release)),
    ]);
    let lease = played.begin().await;
    arrived.notified().await;
    let path = saved_row(&pair.receiver, &pair.to, &played.id, 0)
        .path
        .unwrap();
    let part = path.with_extension("sealed.part");
    flip(&part, 100);
    assert!(!matches!(
        core.read_playback(&lease, 0, 9).await,
        PlaybackRead::Bytes(_)
    ));
    // Failed at once, before the writer hears back.
    wait_attachment(core, &pair.to, &played.id, 0, AttachmentState::Failed).await;
    let token_reads = played.proxy.seen.lock().unwrap().len();
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    // Still failed after the writer's answer and a retry's delay: no
    // retry, no fallback, no copy, nothing signed, nothing owed.
    wait_attachment(core, &pair.to, &played.id, 0, AttachmentState::Failed).await;
    assert!(!part.exists() && !path.exists());
    assert!(core.media_source(&pair.to, &played.id, 0).await.is_none());
    assert_eq!(receipts(pair), 0);
    assert!(played.signed_reads().is_empty());
    let blob = format!("GET /v1/blobs/{}", played.blob_id);
    let later = played.proxy.seen.lock().unwrap()[token_reads..]
        .iter()
        .filter(|seen| seen.request.starts_with(&blob))
        .count();
    assert!(later <= 1, "only the held group's own answer");
}

/// Flip one byte of `part` in place: same length, different bytes.
fn flip(part: &Path, at: u64) {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(part)
        .unwrap();
    let mut byte = [0];
    file.seek(SeekFrom::Start(at)).unwrap();
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(&[byte[0] ^ 1]).unwrap();
    file.sync_all().unwrap();
}

#[tokio::test]
async fn a_tampered_part_fails_and_discards_the_copy() {
    tamper_while_held(|arrived, release| BlobFault::Hold { arrived, release }).await;
}

#[tokio::test]
async fn a_tampered_part_is_not_retried_after_a_503() {
    tamper_while_held(|arrived, release| BlobFault::HoldRefuse {
        arrived,
        release,
        status: 503,
        code: "blob_store_refused",
    })
    .await;
}

#[tokio::test]
async fn a_tampered_part_never_falls_back_to_a_signed_read_after_a_401() {
    tamper_while_held(|arrived, release| BlobFault::HoldRefuse {
        arrived,
        release,
        status: 401,
        code: "unauthorized",
    })
    .await;
}

/// E12, D13: one byte of an earlier group changes on disk, length kept,
/// while a later group is held, and no player rereads it. The copy is
/// checked as read back from disk before it is published: it fails and
/// is discarded, never cached, and nothing is signed or paid.
#[tokio::test]
async fn a_part_changed_on_disk_is_never_published() {
    let played = received().await;
    let pair = &played.pair;
    let core = &pair.ben.core;
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    played.blob_faults(vec![
        BlobFault::Pass,
        BlobFault::Pass,
        BlobFault::Hold {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
    ]);
    let _lease = played.begin().await;
    arrived.notified().await;
    let path = saved_row(&pair.receiver, &pair.to, &played.id, 0)
        .path
        .unwrap();
    let part = path.with_extension("sealed.part");
    flip(&part, 100);
    release.notify_one();
    wait_attachment(core, &pair.to, &played.id, 0, AttachmentState::Failed).await;
    assert!(!part.exists() && !path.exists());
    assert!(core.media_source(&pair.to, &played.id, 0).await.is_none());
    assert_eq!(receipts(pair), 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(played.signed_reads().is_empty());
    assert!(!played.counted());
}
