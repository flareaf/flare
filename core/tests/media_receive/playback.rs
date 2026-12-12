//! A Play's lease ends with what authorizes it (docs/guidelines/app.md F8;
//! envelopes.md E2, E12; delivery.md D13): a removal from the group, End
//! during a waiting read, a stopped Play's demand, a reread that finds the
//! copy changed and a first group that fails its check. Attempts, the
//! continuation and the demand's own column are in `attempts`; clearing,
//! rebinding and unknown ids in `withdraw`.

#[path = "playback_attempts.rs"]
mod attempts;
#[path = "playback_withdraw.rs"]
mod withdraw;

use std::sync::Arc;
use std::time::Duration;

use flare_core::Core;
use flare_core::outcome::{
    AttachmentState, BeginVideoPlayback, Contacts, CreateGroup, DownloadAttachment,
    EndVideoPlayback, GroupChange, GroupInfoResult, PlaybackRead,
};
use tokio::sync::Notify;

use rusqlite::OpenFlags;

use super::fixture::{
    Pair, Part, Trace, VIDEO, local_db, saved_row, send_media, timeline, wait_attachment,
    wait_received,
};
use crate::support::eventually;
use crate::support::people::chat_named;
use crate::support::proxy::{BlobFault, Proxy};

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    bx(kind, &[&[0, 0, 0, 0], body].concat())
}

fn movie() -> Vec<u8> {
    movie_with(true)
}

/// An H.264 MP4 of three committed groups with a whole `avcC`: fast start,
/// or with its `moov` after the media, which must play whole.
fn movie_with(fast_start: bool) -> Vec<u8> {
    let mut url = full(b"url ", &[]);
    url[11] = 1;
    let dinf = bx(
        b"dinf",
        &full(b"dref", &[&1u32.to_be_bytes()[..], &url].concat()),
    );
    let avcc = [
        1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0, 0x1f, 1, 0, 2, 0x68, 0xee,
    ];
    let avc1 = bx(b"avc1", &[&[0; 78][..], &bx(b"avcC", &avcc)].concat());
    let stsd = full(b"stsd", &[&1u32.to_be_bytes()[..], &avc1].concat());
    let minf = bx(b"minf", &[dinf, bx(b"stbl", &stsd)].concat());
    let hdlr = full(b"hdlr", &[&[0; 4][..], b"vide", &[0; 12]].concat());
    let trak = bx(b"trak", &bx(b"mdia", &[hdlr, minf].concat()));
    let moov = bx(b"moov", &[full(b"mvhd", &[0; 96]), trak].concat());
    let data: Vec<u8> = (0..2_500_000u32).map(|at| (at % 251) as u8).collect();
    let (ftyp, mdat) = (bx(b"ftyp", b"isom\0\0\0\0isomavc1"), bx(b"mdat", &data));
    if fast_start {
        [ftyp, moov, mdat].concat()
    } else {
        [ftyp, mdat, moov].concat()
    }
}

struct Played {
    pair: Pair,
    proxy: Proxy,
    id: String,
    golden: Vec<u8>,
    blob_id: String,
}

impl Played {
    /// Ana sends the movie on a relaying cell; Ben's reads pass the proxy,
    /// which applies `faults` to his next blob reads in order.
    async fn new(faults: Vec<BlobFault>) -> Self {
        Self::with(movie(), faults).await
    }

    async fn with(golden: Vec<u8>, faults: Vec<BlobFault>) -> Self {
        Self::kind(VIDEO, golden, faults).await
    }

    async fn kind(kind: &str, golden: Vec<u8>, faults: Vec<BlobFault>) -> Self {
        let (pair, proxy) = Pair::traced("relay", Trace::Receiver).await;
        let id = pair
            .send(&[Part::named("coast.mp4", kind, &golden)], "")
            .await;
        wait_received(&pair.ben.core, &pair.to, &id).await;
        let blob_id = saved_row(&pair.sender, &pair.from, &id, 0).blob_id;
        for fault in faults {
            proxy.fault(&format!("GET /v1/blobs/{blob_id}"), fault);
        }
        Self {
            pair,
            proxy,
            id,
            golden,
            blob_id,
        }
    }

    fn core(&self) -> &Core {
        &self.pair.ben.core
    }

    async fn try_begin(&self, attempt: &str) -> BeginVideoPlayback {
        let core = self.core();
        core.begin_video_playback(&self.pair.to, &self.id, 0, attempt)
            .await
    }

    async fn begin(&self, attempt: &str) -> String {
        match self.try_begin(attempt).await {
            BeginVideoPlayback::Streaming { playback_id, .. } => playback_id,
            other => panic!("expected a lease, got {other:?}"),
        }
    }

    /// The row's Play demand, read straight from the store.
    fn demanded(&self) -> bool {
        local_db(&self.pair.receiver, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .query_row(
                "SELECT play_demand FROM attachments
                 WHERE chat_id = ?1 AND message_id = ?2 AND idx = 0",
                (&self.pair.to, &self.id),
                |row| row.get(0),
            )
            .unwrap()
    }

    fn signed_reads(&self) -> usize {
        let path = format!("GET /v1/blobs/{}", self.blob_id);
        let seen = self.proxy.seen.lock().unwrap();
        seen.iter()
            .filter(|seen| seen.request.starts_with(&path) && seen.signed)
            .count()
    }

    async fn state(&self) -> (AttachmentState, bool) {
        let messages = timeline(self.core(), &self.pair.to).await;
        let message = messages.iter().find(|message| message.id == self.id);
        let part = &message.unwrap().attachments[0];
        (part.state, part.manual_download)
    }
}

fn hold() -> (Arc<Notify>, Arc<Notify>, BlobFault) {
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let fault = BlobFault::Hold {
        arrived: Arc::clone(&arrived),
        release: Arc::clone(&release),
    };
    (arrived, release, fault)
}

#[tokio::test]
async fn progressive_end_wakes_a_waiting_read() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![BlobFault::Pass, BlobFault::Pass, held]).await;
    let core = played.core();
    let lease = played.begin("a1").await;
    arrived.notified().await;
    // Out-of-range and reversed reads touch nothing: the lease still serves.
    let last = played.golden.len() as u64 - 1;
    for (start, end) in [
        (u64::MAX - 1, u64::MAX),
        (10, 5),
        (0, 1 << 20),
        (0, last + 1),
    ] {
        assert_eq!(
            core.read_playback(&lease, start, end).await,
            PlaybackRead::Gone
        );
    }
    assert_eq!(
        core.read_playback(&lease, 0, 9).await,
        PlaybackRead::Bytes(played.golden[..10].to_vec())
    );
    // Group 2 is held: a read of the tail waits for it.
    let reader = played.core().clone();
    let id = lease.clone();
    let read = tokio::spawn(async move { reader.read_playback(&id, last - 9, last).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        played.core().end_video_playback(&lease).await,
        EndVideoPlayback::Ended
    );
    // Gone well inside the read's three-second wait, never Busy.
    let answer = tokio::time::timeout(Duration::from_secs(1), read).await;
    assert_eq!(answer.unwrap().unwrap(), PlaybackRead::Gone);
    assert_eq!(
        played.core().read_playback(&lease, 0, 9).await,
        PlaybackRead::Gone
    );
    release.notify_one();
}

#[tokio::test]
async fn progressive_stopped_play_cancels_its_own_transfer() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![BlobFault::Pass, held]).await;
    // Video is not fetched by itself on this network: only the Play wants it.
    assert!(played.state().await.1);
    let lease = played.begin("a1").await;
    arrived.notified().await;
    assert!(!played.state().await.1, "the Play wants the row");
    assert!(played.demanded());
    assert_eq!(
        played.core().end_video_playback(&lease).await,
        EndVideoPlayback::Ended
    );
    // Lowered before End answered.
    assert!(!played.demanded());
    eventually("the row waits for a tap again", || async {
        (played.state().await == (AttachmentState::Remote, true)).then_some(())
    })
    .await;
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(played.state().await, (AttachmentState::Remote, true));
    assert!(
        played
            .core()
            .media_source(&played.pair.to, &played.id, 0)
            .await
            .is_none()
    );
    assert_eq!(played.signed_reads(), 0);
    // An explicit download is another consumer: it finishes the copy.
    assert_eq!(
        played
            .core()
            .download_attachment(&played.pair.to, &played.id, 0)
            .await,
        DownloadAttachment::Queued
    );
    let core = played.core();
    wait_attachment(
        core,
        &played.pair.to,
        &played.id,
        0,
        AttachmentState::Cached,
    )
    .await;
}

#[tokio::test]
async fn progressive_tamper_on_reread_fails_the_transfer() {
    let (arrived, release, held) = hold();
    let played = Played::new(vec![BlobFault::Pass, held]).await;
    let lease = played.begin("a1").await;
    arrived.notified().await;
    let PlaybackRead::Bytes(head) = played.core().read_playback(&lease, 0, 9).await else {
        panic!("expected the verified prefix");
    };
    assert_eq!(head, played.golden[..10]);
    // Group 0 changes on disk after the writer verified it.
    let path = saved_row(&played.pair.receiver, &played.pair.to, &played.id, 0)
        .path
        .unwrap();
    let part = path.with_extension("sealed.part");
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&part, bytes).unwrap();
    assert_eq!(
        played.core().read_playback(&lease, 0, 9).await,
        PlaybackRead::Gone
    );
    // The writer fails that copy: never cached, never counted.
    release.notify_one();
    let core = played.core();
    wait_attachment(
        core,
        &played.pair.to,
        &played.id,
        0,
        AttachmentState::Failed,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        core.media_source(&played.pair.to, &played.id, 0)
            .await
            .is_none()
    );
    assert_eq!(played.signed_reads(), 0);
    // The same Play cannot go on to an ordinary download of that copy.
    assert_eq!(
        core.continue_video_playback("a1").await,
        DownloadAttachment::Failed
    );
    assert_eq!(played.state().await.0, AttachmentState::Failed);
}

#[tokio::test]
async fn progressive_bad_first_group_fails_the_play() {
    let played = Played::new(vec![BlobFault::Corrupt]).await;
    let core = played.core();
    assert_eq!(played.try_begin("a1").await, BeginVideoPlayback::Failed);
    wait_attachment(
        core,
        &played.pair.to,
        &played.id,
        0,
        AttachmentState::Failed,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(played.signed_reads(), 0);
}

/// Ana makes a group with Ben: its id on each side.
pub(super) async fn group(pair: &Pair) -> (String, String) {
    let (ana, ben) = (&pair.ana.core, &pair.ben.core);
    let reach = eventually("Ben has reach", || async {
        let Contacts::Ok { contacts } = ana.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|row| row.reachable && row.name.as_deref() == Some("Ben"))
            .map(|row| row.id)
    })
    .await;
    let CreateGroup::Started { chat_id } = ana.create_group("Crew", &[reach], false).await else {
        panic!("could not make the group");
    };
    let ben_group = eventually("Ben joins the group", || async {
        chat_named(ben, "Crew")
            .await
            .filter(|chat| chat.people == 2)
            .map(|chat| chat.id)
    })
    .await;
    (chat_id, ben_group)
}

/// Ana removes Ben from her group.
pub(super) async fn remove_ben(pair: &Pair, ana_group: &str) {
    let ana = &pair.ana.core;
    let GroupInfoResult::Ok { info } = ana.group_info(ana_group).await else {
        panic!("no group info");
    };
    let member = info.members.into_iter().find(|row| !row.me).unwrap().id;
    assert_eq!(
        ana.remove_members(ana_group, &[member]).await,
        GroupChange::Done
    );
}

#[tokio::test]
async fn progressive_removal_ends_lease_reads() {
    let pair = Pair::start().await;
    let (ana, ben) = (&pair.ana.core, &pair.ben.core);
    let (ana_group, ben_group) = group(&pair).await;
    let golden = movie();
    let id = send_media(
        ana,
        &ana_group,
        &[Part::named("coast.mp4", VIDEO, &golden)],
        "",
    )
    .await;
    wait_received(ben, &ben_group, &id).await;
    let BeginVideoPlayback::Streaming { playback_id, .. } =
        ben.begin_video_playback(&ben_group, &id, 0, "a1").await
    else {
        panic!("expected a lease");
    };
    wait_attachment(ben, &ben_group, &id, 0, AttachmentState::Cached).await;
    assert_eq!(
        ben.read_playback(&playback_id, 0, 9).await,
        PlaybackRead::Bytes(golden[..10].to_vec())
    );
    remove_ben(&pair, &ana_group).await;
    // The removal commit ends the lease's reads, while the whole cached
    // copy stays the history it was.
    eventually("the removed member's lease answers nothing", || async {
        (ben.read_playback(&playback_id, 0, 9).await == PlaybackRead::Gone).then_some(())
    })
    .await;
    assert!(ben.media_source(&ben_group, &id, 0).await.is_some());
}
