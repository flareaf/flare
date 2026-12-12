//! Verified-prefix playback over a real relay (docs/guidelines/envelopes.md
//! E12; app.md F8; delivery.md D13): a Play reads authenticated groups with
//! the group's token, serves only checked bytes, never asks for the tail
//! with the device's signature early, and counts its read only after the
//! whole copy is durable.

use std::sync::Arc;
use std::time::Duration;

use flare_core::outcome::{AttachmentState, BeginVideoPlayback, PlaybackRead};
use rusqlite::{Connection, OpenFlags};
use tokio::sync::Notify;

use super::fixture::{Pair, Part, Trace, VIDEO, saved_row, wait_attachment, wait_received};
use crate::support::eventually;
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

/// A fast-start H.264 MP4 of three committed groups, its picture data a
/// counting pattern.
pub(super) fn movie() -> Vec<u8> {
    let mut url = full(b"url ", &[]);
    url[11] = 1;
    let dinf = bx(
        b"dinf",
        &full(b"dref", &[&1u32.to_be_bytes()[..], &url].concat()),
    );
    let avc1 = bx(
        b"avc1",
        &[
            &[0; 78][..],
            &bx(
                b"avcC",
                &[
                    1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0, 0x1f, 1, 0, 2, 0x68, 0xee,
                ],
            ),
        ]
        .concat(),
    );
    let stsd = full(b"stsd", &[&1u32.to_be_bytes()[..], &avc1].concat());
    let minf = bx(b"minf", &[dinf, bx(b"stbl", &stsd)].concat());
    let hdlr = full(b"hdlr", &[&[0; 4][..], b"vide", &[0; 12]].concat());
    let trak = bx(b"trak", &bx(b"mdia", &[hdlr, minf].concat()));
    let moov = bx(b"moov", &[full(b"mvhd", &[0; 96]), trak].concat());
    let data: Vec<u8> = (0..2_500_000u32).map(|at| (at % 249) as u8).collect();
    [
        bx(b"ftyp", b"isom\0\0\0\0isomavc1"),
        moov,
        bx(b"mdat", &data),
    ]
    .concat()
}

pub(super) struct Played {
    pub pair: Pair,
    pub proxy: Proxy,
    pub id: String,
    pub golden: Vec<u8>,
    pub blob_id: String,
}

/// Ana sends the movie on a relaying cell; Ben's reads pass the proxy.
pub(super) async fn received() -> Played {
    let (pair, proxy) = Pair::traced("relay", Trace::Receiver).await;
    let golden = movie();
    let id = pair
        .send(&[Part::named("coast.mp4", VIDEO, &golden)], "")
        .await;
    wait_received(&pair.ben.core, &pair.to, &id).await;
    let blob_id = saved_row(&pair.sender, &pair.from, &id, 0).blob_id;
    Played {
        pair,
        proxy,
        id,
        golden,
        blob_id,
    }
}

impl Played {
    /// Queue a fault for each of the next blob reads, in order.
    pub(super) fn blob_faults(&self, faults: Vec<BlobFault>) {
        for fault in faults {
            self.proxy
                .fault(&format!("GET /v1/blobs/{}", self.blob_id), fault);
        }
    }

    pub(super) async fn begin(&self) -> String {
        let core = &self.pair.ben.core;
        match core
            .begin_video_playback(&self.pair.to, &self.id, 0, "a1")
            .await
        {
            BeginVideoPlayback::Streaming {
                playback_id,
                codecs,
            } => {
                assert_eq!(codecs, "video/mp4; codecs=\"avc1.64001f\"");
                playback_id
            }
            other => panic!("expected a lease, got {other:?}"),
        }
    }

    /// Blob reads the receiver signed so far, and their ranges.
    pub(super) fn signed_reads(&self) -> Vec<Option<String>> {
        let path = format!("GET /v1/blobs/{}", self.blob_id);
        self.proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.request.starts_with(&path) && seen.signed)
            .map(|seen| seen.range.clone())
            .collect()
    }

    pub(super) fn counted(&self) -> bool {
        let db = Connection::open_with_flags(
            self.pair.cell.database(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.busy_timeout(Duration::from_secs(2)).unwrap();
        db.query_row(
            "SELECT state = 'gone' OR reads = 1 FROM blobs WHERE blob_id = ?1",
            [&self.blob_id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    }
}

pub(super) fn hold() -> (Arc<Notify>, Arc<Notify>, BlobFault) {
    let (arrived, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let fault = BlobFault::Hold {
        arrived: Arc::clone(&arrived),
        release: Arc::clone(&release),
    };
    (arrived, release, fault)
}

#[tokio::test]
async fn progressive_prefix_plays_before_durable_cache() {
    let played = received().await;
    let core = &played.pair.ben.core;
    let (arrived, release, held) = hold();
    played.blob_faults(vec![BlobFault::Pass, BlobFault::Pass, held]);
    let lease = played.begin().await;
    arrived.notified().await;
    // Group 2 is held: the first bytes play from checked groups, while no
    // complete source exists for save, forward or the cached route.
    let PlaybackRead::Bytes(head) = core.read_playback(&lease, 0, 65_535).await else {
        panic!("expected the verified prefix");
    };
    assert_eq!(head, played.golden[..65_536]);
    assert_eq!(
        core.playback_len(&lease).await,
        Some(played.golden.len() as u64)
    );
    assert!(
        core.media_source(&played.pair.to, &played.id, 0)
            .await
            .is_none()
    );
    assert!(played.signed_reads().is_empty(), "token reads only");
    assert!(!played.counted());
    release.notify_one();
    wait_attachment(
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
    // Only now the one signed read of the final byte, and the relay counts it.
    eventually("the final byte is read once, signed", || async {
        (played.signed_reads().len() == 1).then_some(())
    })
    .await;
    let total = flare_core::blob::padme::sealed_len(played.golden.len() as u64);
    let tail = format!("bytes={}-{}", total - 1, total - 1);
    assert_eq!(played.signed_reads(), [Some(tail)]);
    eventually("the relay counts Ben's read", || async {
        played.counted().then_some(())
    })
    .await;
    // The promoted lease keeps serving the same verified bytes.
    let last = played.golden.len() as u64 - 1;
    assert!(matches!(
        core.read_playback(&lease, last, last).await,
        PlaybackRead::Bytes(byte) if byte == played.golden[last as usize..]
    ));
}

#[tokio::test]
async fn progressive_tail_seek_does_not_consume_relay() {
    let played = received().await;
    let core = &played.pair.ben.core;
    let (arrived, release, held) = hold();
    played.blob_faults(vec![BlobFault::Pass, held]);
    let lease = played.begin().await;
    arrived.notified().await;
    // A seek to the end waits for the sequential prefix, then gives up
    // with no bytes, no sparse tail fetch and no signed read.
    let last = played.golden.len() as u64 - 1;
    assert_eq!(
        core.read_playback(&lease, last - 99, last).await,
        PlaybackRead::Busy
    );
    assert!(played.signed_reads().is_empty());
    assert!(!played.counted());
    release.notify_one();
    wait_attachment(
        core,
        &played.pair.to,
        &played.id,
        0,
        AttachmentState::Cached,
    )
    .await;
    assert!(matches!(
        core.read_playback(&lease, last - 99, last).await,
        PlaybackRead::Bytes(bytes) if bytes == played.golden[last as usize - 99..]
    ));
}

#[tokio::test]
async fn progressive_corrupt_or_revoked_range_returns_no_bytes() {
    let played = received().await;
    let core = &played.pair.ben.core;
    played.blob_faults(vec![BlobFault::Pass, BlobFault::Corrupt]);
    let lease = played.begin().await;
    // Group 1 fails its commitment: the row fails, nothing is served and
    // no read is ever signed for a tampered copy.
    wait_attachment(
        core,
        &played.pair.to,
        &played.id,
        0,
        AttachmentState::Failed,
    )
    .await;
    let group1 = 1_100_000;
    assert_eq!(
        core.read_playback(&lease, group1, group1 + 9).await,
        PlaybackRead::Gone
    );
    assert_eq!(core.read_playback(&lease, 0, 9).await, PlaybackRead::Gone);
    assert!(
        core.media_source(&played.pair.to, &played.id, 0)
            .await
            .is_none()
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(played.signed_reads().is_empty());
    // An ended lease answers nothing, and its id cannot be ended twice.
    assert_eq!(
        core.end_video_playback(&lease).await,
        flare_core::outcome::EndVideoPlayback::Gone
    );
}

#[tokio::test]
async fn progressive_crash_recovers_before_counting() {
    let played = received().await;
    let core = &played.pair.ben.core;
    let (arrived, _release, held) = hold();
    played.blob_faults(vec![BlobFault::Pass, held]);
    let lease = played.begin().await;
    arrived.notified().await;
    // The process stops with a verified part and nothing counted: the
    // session goes, the lease answers nothing.
    core.pause().await;
    assert_eq!(core.read_playback(&lease, 0, 9).await, PlaybackRead::Gone);
    assert!(played.signed_reads().is_empty());
    assert!(!played.counted());
    // Back again, an ordinary want resumes the transfer token-only from
    // the verified part, and the copy is whole before any count.
    core.resume();
    assert_eq!(
        core.download_attachment(&played.pair.to, &played.id, 0)
            .await,
        flare_core::outcome::DownloadAttachment::Queued
    );
    wait_attachment(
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
    eventually("the relay counts Ben's read once", || async {
        played.counted().then_some(())
    })
    .await;
    // No signed read ever but the final byte's, after the durable copy.
    let total = flare_core::blob::padme::sealed_len(played.golden.len() as u64);
    let tail = format!("bytes={}-{}", total - 1, total - 1);
    assert_eq!(played.signed_reads(), [Some(tail)]);
}
