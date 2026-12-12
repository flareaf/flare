//! A Play is an attempt the caller names (docs/guidelines/app.md F6, F8;
//! envelopes.md E12; delivery.md D13): End cancels it while it is pending,
//! a newer Play supersedes it, its continuation goes on to the whole copy
//! only for the copy it began on, and its demand for the row is its own,
//! untouched by a network change. A lease's length and its waiting reads
//! follow the transfer, the session and the group membership too.

use std::time::Duration;

use flare_core::outcome::{
    AttachmentState, BeginVideoPlayback, DownloadAttachment, EndVideoPlayback, Network,
    PlaybackRead, SetNetwork,
};

use super::super::fixture::{Pair, Part, Trace, VIDEO, saved_row, send_media, wait_received};
use super::{Played, hold, movie_with};
use crate::support::eventually;
use crate::support::proxy::BlobFault;

/// Every playback future crosses threads, as the shell's commands need.
fn sends<T: Send>(_: &T) {}

#[tokio::test]
async fn progressive_stopped_pending_play_never_leases_or_downloads() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![held]).await;
    let (core, to, id) = (
        played.core().clone(),
        played.pair.to.clone(),
        played.id.clone(),
    );
    let begin = tokio::spawn(async move { core.begin_video_playback(&to, &id, 0, "a1").await });
    // Group 0 is held: the Play is still pending when it stops.
    arrived.notified().await;
    assert!(played.demanded());
    let end = played.core().end_video_playback("a1");
    sends(&end);
    assert_eq!(end.await, EndVideoPlayback::Ended);
    assert!(!played.demanded(), "lowered before End answered");
    let late = tokio::time::timeout(Duration::from_secs(2), begin).await;
    assert_eq!(late.unwrap().unwrap(), BeginVideoPlayback::Gone);
    // The held group is answered after the stop: nothing comes of it.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(played.state().await, (AttachmentState::Remote, true));
    let core = played.core();
    assert!(
        core.media_source(&played.pair.to, &played.id, 0)
            .await
            .is_none()
    );
    assert_eq!(played.signed_reads(), 0);
    let carry_on = core.continue_video_playback("a1");
    sends(&carry_on);
    assert_eq!(carry_on.await, DownloadAttachment::Gone);
    assert_eq!(core.end_video_playback("a1").await, EndVideoPlayback::Gone);
    // An id is used once, even by a Begin that comes after its End.
    assert_eq!(played.try_begin("a1").await, BeginVideoPlayback::Gone);
}

#[tokio::test]
async fn progressive_newer_play_supersedes_a_pending_one() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![held]).await;
    let begin = |attempt: &'static str| {
        let (core, to, id) = (
            played.core().clone(),
            played.pair.to.clone(),
            played.id.clone(),
        );
        tokio::spawn(async move { core.begin_video_playback(&to, &id, 0, attempt).await })
    };
    let first = begin("a1");
    arrived.notified().await;
    let second = begin("a2");
    let first = tokio::time::timeout(Duration::from_secs(2), first).await;
    assert_eq!(first.unwrap().unwrap(), BeginVideoPlayback::Gone);
    release.notify_one();
    let BeginVideoPlayback::Streaming { playback_id, .. } = second.await.unwrap() else {
        panic!("the newer Play leases");
    };
    let core = played.core();
    assert_eq!(
        core.read_playback(&playback_id, 0, 9).await,
        PlaybackRead::Bytes(played.golden[..10].to_vec())
    );
    assert!(played.demanded(), "the newer Play keeps the row's demand");
    assert_eq!(core.end_video_playback("a1").await, EndVideoPlayback::Gone);
    assert_eq!(
        core.continue_video_playback("a1").await,
        DownloadAttachment::Gone
    );
    let len = core.playback_len(&playback_id);
    sends(&len);
    assert_eq!(len.await, Some(played.golden.len() as u64));
}

#[tokio::test]
async fn progressive_fallback_continues_to_the_whole_copy() {
    let played = Played::with(movie_with(false), Vec::new()).await;
    // The opening must play whole: the same Play continues instead.
    assert_eq!(played.try_begin("a1").await, BeginVideoPlayback::Fallback);
    assert!(!played.demanded());
    let core = played.core();
    assert_eq!(
        core.continue_video_playback("a1").await,
        DownloadAttachment::Queued
    );
    super::wait_attachment(
        core,
        &played.pair.to,
        &played.id,
        0,
        AttachmentState::Cached,
    )
    .await;
    let source = core
        .media_source(&played.pair.to, &played.id, 0)
        .await
        .unwrap();
    assert_eq!(
        source.read_range(0, source.plain_len - 1).unwrap(),
        played.golden
    );
    // A continuation is used once.
    assert_eq!(
        core.continue_video_playback("a1").await,
        DownloadAttachment::Gone
    );
}

#[tokio::test]
async fn progressive_play_demand_survives_a_network_change() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![BlobFault::Pass, held]).await;
    let core = played.core();
    let lease = played.begin("a1").await;
    arrived.notified().await;
    // A network that fetches nothing by itself drops automatic wants only.
    assert_eq!(core.set_network(Network::Unknown).await, SetNetwork::Ok);
    assert_eq!(core.set_network(Network::Cellular).await, SetNetwork::Ok);
    assert!(played.demanded());
    assert!(!played.state().await.1, "the Play still schedules the row");
    release.notify_one();
    let last = played.golden.len() as u64 - 1;
    let tail = eventually("the Play's transfer reaches the tail", || async {
        match core.read_playback(&lease, last - 9, last).await {
            PlaybackRead::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    })
    .await;
    assert_eq!(tail, played.golden[last as usize - 9..]);
}

#[tokio::test]
async fn progressive_length_follows_a_failed_transfer() {
    let (_arrived, _release, held) = hold();
    let refused = BlobFault::Refuse {
        status: 401,
        code: "unauthorized",
        retry_after: None,
        after_forward: false,
    };
    let played = Played::new(vec![BlobFault::Pass, refused, held]).await;
    let core = played.core();
    let lease = played.begin("a1").await;
    // The token stops working: the writer ends and the row is no longer
    // this lease's source, though it is still downloading.
    eventually("the lease's length answers nothing", || async {
        core.playback_len(&lease).await.is_none().then_some(())
    })
    .await;
    assert_eq!(core.read_playback(&lease, 0, 9).await, PlaybackRead::Gone);
}

#[tokio::test]
async fn progressive_waiting_read_follows_the_session() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![BlobFault::Pass, BlobFault::Pass, held]).await;
    let lease = played.begin("a1").await;
    arrived.notified().await;
    let last = played.golden.len() as u64 - 1;
    let (reader, id) = (played.core().clone(), lease.clone());
    let read = tokio::spawn(async move { reader.read_playback(&id, last - 9, last).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    played.core().pause().await;
    // Gone inside the read's three-second wait, never Busy.
    let answer = tokio::time::timeout(Duration::from_secs(2), read).await;
    assert_eq!(answer.unwrap().unwrap(), PlaybackRead::Gone);
    release.notify_one();
}

#[tokio::test]
async fn progressive_waiting_read_follows_membership() {
    let (pair, proxy) = Pair::traced("relay", Trace::Receiver).await;
    let (ana, ben) = (&pair.ana.core, &pair.ben.core);
    let (ana_group, ben_group) = super::group(&pair).await;
    let golden = movie_with(true);
    let id = send_media(
        ana,
        &ana_group,
        &[Part::named("coast.mp4", VIDEO, &golden)],
        "",
    )
    .await;
    wait_received(ben, &ben_group, &id).await;
    let blob_id = saved_row(&pair.sender, &ana_group, &id, 0).blob_id;
    let (arrived, release, held) = hold();
    for fault in [BlobFault::Pass, BlobFault::Pass, held] {
        proxy.fault(&format!("GET /v1/blobs/{blob_id}"), fault);
    }
    let BeginVideoPlayback::Streaming { playback_id, .. } =
        ben.begin_video_playback(&ben_group, &id, 0, "a1").await
    else {
        panic!("expected a lease");
    };
    arrived.notified().await;
    // A read of the held tail is waiting when the removal arrives.
    let last = golden.len() as u64 - 1;
    let (reader, lease) = (ben.clone(), playback_id.clone());
    let read = tokio::spawn(async move { reader.read_playback(&lease, last - 9, last).await });
    super::remove_ben(&pair, &ana_group).await;
    let answer = tokio::time::timeout(Duration::from_secs(5), read).await;
    assert_eq!(answer.unwrap().unwrap(), PlaybackRead::Gone);
    release.notify_one();
}
