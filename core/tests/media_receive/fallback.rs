//! A progressive transfer's ordinary signed fallback is checked again just
//! before every send, with its nonce in hand (docs/guidelines/envelopes.md
//! E12; delivery.md D13): once the person is out of the group, the copy
//! is gone or its demand ended, nothing more is sent.

use std::sync::Arc;
use std::time::Duration;

use flare_core::outcome::{BeginVideoPlayback, ChatState, DownloadAttachment};
use tokio::sync::Notify;

use super::fixture::{Pair, Part, Trace, VIDEO, saved_row, send_media, wait_received};
use super::playback::{group, remove_ben};
use super::progressive::movie;
use super::receipts::reads;
use crate::support::eventually;
use crate::support::people::chat_named;
use crate::support::proxy::BlobFault;

/// Group 1's token is refused (401), so the transfer falls back to a
/// signed read, which the relay holds and then refuses too. Ben is removed
/// meanwhile: the 401's retry with a fresh nonce is checked again and never
/// sent. (The worker's own retry, two seconds on, is task 18's ordinary
/// read, which the relay answers for itself.)
#[tokio::test]
async fn a_removed_member_never_sends_the_fallback_read_again() {
    let (pair, proxy) = Pair::traced("relay", Trace::Receiver).await;
    let (ana, ben) = (&pair.ana.core, &pair.ben.core);
    let (ana_group, ben_group) = group(&pair).await;
    let golden = movie();
    let parts = [Part::named("coast.mp4", VIDEO, &golden)];
    let id = send_media(ana, &ana_group, &parts, "").await;
    wait_received(ben, &ben_group, &id).await;
    let blob_id = saved_row(&pair.sender, &ana_group, &id, 0).blob_id;
    let blob = format!("GET /v1/blobs/{blob_id}");
    let refused = || {
        let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let fault = BlobFault::HoldRefuse {
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
            status: 401,
            code: "unauthorized",
        };
        (arrived, release, fault)
    };
    let (token_arrived, token_release, token) = refused();
    let (arrived, release, signed) = refused();
    for fault in [BlobFault::Pass, token, signed] {
        proxy.fault(&blob, fault);
    }
    let begun = ben.begin_video_playback(&ben_group, &id, 0, "a1").await;
    assert!(matches!(begun, BeginVideoPlayback::Streaming { .. }));
    // A want of its own keeps the row due, whatever becomes of the Play.
    assert_eq!(
        ben.download_attachment(&ben_group, &id, 0).await,
        DownloadAttachment::Queued
    );
    token_arrived.notified().await;
    token_release.notify_one();
    arrived.notified().await;
    remove_ben(&pair, &ana_group).await;
    eventually("Ben is out of the group", || async {
        chat_named(ben, "Crew")
            .await
            .filter(|chat| chat.state == ChatState::Removed)
    })
    .await;
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    // Only the held read, refused: nothing signed after the removal.
    assert_eq!(reads(&proxy, &blob_id, true).len(), 1);
}
