//! Blob transfer journeys against a real cell (docs/guidelines/delivery.md
//! D13; docs/guidelines/envelopes.md E1; frontend decisions 34 and task 05).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

#[path = "blobs/download.rs"]
mod download;

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use flare_core::blob::crypto::{Sealed, seal_bytes};
use flare_core::blob::{BlobRef, Upload};
use flare_core::outcome::Event;
use support::people::{connect, create_account};
use support::proxy::{BlobFault, Proxy};
use support::{Cell, Device};

const MIB: u64 = 1024 * 1024;
const PATCH: &str = "PATCH /v1/uploads/";
const HEAD: &str = "HEAD /v1/uploads/";

struct Pair {
    cell: Cell,
    ana: Device,
    ana_chat: String,
    ben: Device,
    ben_chat: String,
}

impl Pair {
    async fn on(retention: &str) -> Self {
        let cell = Cell::start_with(&[
            ("FLARE_BLOB_RETENTION", retention),
            ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ])
        .await;
        Self::joined(cell).await
    }

    async fn joined(cell: Cell) -> Self {
        let ana = Device::new(&cell.addr);
        let ben = Device::new(&cell.addr);
        let a = ana.start();
        let b = ben.start();
        create_account(&a.core, "Ana").await;
        create_account(&b.core, "Ben").await;
        let (ana_chat, ben_chat) = connect(&a, &b).await;
        // Every test reopens these installs: wait until both apps let go.
        a.stop().await;
        b.stop().await;
        Self {
            cell,
            ana,
            ana_chat,
            ben,
            ben_chat,
        }
    }

    async fn uploaded(&self, fixture: &Fixture) -> BlobRef {
        let (ana, _) = self.ana.open();
        let result = ana
            .upload_sealed(&self.ana_chat, "send", &fixture.staged, &fixture.sealed)
            .await;
        done(result, "send")
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    staged: PathBuf,
    sealed: Sealed,
}

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn fixture(len: usize) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("staged");
    let (sealed, stream) = seal_bytes(&payload(len)).unwrap();
    fs::write(&staged, stream).unwrap();
    Fixture {
        dir,
        staged,
        sealed,
    }
}

fn done(result: Upload, id: &str) -> BlobRef {
    let Upload::Done { transfer_id, blob } = result else {
        panic!("upload did not finish")
    };
    assert_eq!(transfer_id, id);
    blob
}

fn interrupted(id: &str) -> Upload {
    Upload::Interrupted {
        transfer_id: id.to_owned(),
    }
}

fn failed(id: &str) -> Upload {
    Upload::Failed {
        transfer_id: id.to_owned(),
    }
}

fn refuse(
    proxy: &Proxy,
    status: u16,
    code: &'static str,
    retry_after: Option<u64>,
    after_forward: bool,
) {
    proxy.fault(
        PATCH,
        BlobFault::Refuse {
            status,
            code,
            retry_after,
            after_forward,
        },
    );
}

#[tokio::test]
async fn an_upload_resumes_after_a_lost_piece() {
    let mut pair = Pair::on("relay").await;
    let proxy = Proxy::start(pair.cell.port).await;
    pair.ana.addr.base.clone_from(&proxy.base);
    let fixture = fixture(2_500_000);
    let (ana, first_events) = pair.ana.open();
    *proxy.lose.lock().unwrap() = Some(PATCH.to_owned());
    assert_eq!(
        ana.upload_sealed(&pair.ana_chat, "t1", &fixture.staged, &fixture.sealed)
            .await,
        interrupted("t1"),
    );
    drop(ana);

    let (ana, resumed_events) = pair.ana.open();
    let blob = done(ana.resume_upload("t1").await, "t1");
    assert!(blob.key == fixture.sealed.key);
    assert_eq!(blob.digest, Some(fixture.sealed.digest));
    assert_eq!(blob.plain_len, fixture.sealed.plain_len);
    assert!(fixture.staged.exists());
    assert_eq!(ana.resume_upload("t1").await, failed("t1"));

    let seen = proxy.seen.lock().unwrap();
    let starts = seen
        .iter()
        .filter(|row| row.request.starts_with("POST /v1/blobs "));
    assert_eq!(starts.count(), 1);
    let after_loss = seen.iter().skip_while(|row| !row.lost).collect::<Vec<_>>();
    assert_eq!(after_loss.len(), 4);
    assert_eq!(after_loss[0].upload_offset, Some(0));
    assert!(after_loss[0].status.contains(" 204 "));
    assert!(after_loss[1].request.starts_with(HEAD));
    assert_eq!(after_loss[2].upload_offset, Some(MIB));
    assert_eq!(after_loss[3].upload_offset, Some(2 * MIB));

    let mut progress = Vec::new();
    for events in [first_events, resumed_events] {
        for event in events.lock().unwrap().iter() {
            if let Event::Progress {
                transfer_id,
                done,
                total,
            } = event
            {
                assert_eq!(transfer_id, "t1");
                assert_eq!(*total, fixture.sealed.sealed_len);
                progress.push(*done);
            }
        }
    }
    assert_eq!(progress, [0, MIB, 2 * MIB, fixture.sealed.sealed_len]);
}

#[tokio::test]
async fn piece_refusals_reconcile_wait_and_keep_the_upload() {
    let disk = tempfile::tempdir().unwrap();
    let backend = disk.path().join("blobs");
    let offline = disk.path().join("offline");
    let setting = format!("file://{}", backend.display());
    let cell = Cell::start_with(&[
        ("FLARE_BLOBS", &setting),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
    ])
    .await;
    let mut pair = Pair::joined(cell).await;
    let proxy = Proxy::start(pair.cell.port).await;
    pair.ana.addr.base.clone_from(&proxy.base);
    let fixture = fixture(3_500_000);
    let (ana, _) = pair.ana.open();
    for (status, code, retry_after, after_forward) in [
        (409, "offset_mismatch", None, true),
        (429, "rate_limited", Some(1), false),
        (408, "piece_too_slow", None, true),
        (422, "piece_ended_early", None, true),
    ] {
        refuse(&proxy, status, code, retry_after, after_forward);
    }
    assert_eq!(
        ana.upload_sealed(&pair.ana_chat, "t2", &fixture.staged, &fixture.sealed)
            .await,
        interrupted("t2"),
    );
    assert_eq!(ana.resume_upload("t2").await, interrupted("t2"));
    // statvfs can still check the filesystem, but the backend cannot
    // create a blob under a regular file. The last piece remains staged.
    fs::rename(&backend, &offline).unwrap();
    fs::write(&backend, []).unwrap();
    assert_eq!(ana.resume_upload("t2").await, interrupted("t2"));
    fs::remove_file(&backend).unwrap();
    fs::rename(&offline, &backend).unwrap();
    let blob = done(ana.resume_upload("t2").await, "t2");
    assert_eq!(blob.digest, Some(fixture.sealed.digest));

    {
        let seen = proxy.seen.lock().unwrap();
        let patches = seen
            .iter()
            .filter(|row| row.request.starts_with(PATCH))
            .collect::<Vec<_>>();
        let offsets: Vec<_> = patches.iter().filter_map(|row| row.upload_offset).collect();
        assert_eq!(
            offsets,
            [0, MIB, MIB, 2 * MIB, 3 * MIB, fixture.sealed.sealed_len]
        );
        assert!(
            patches[4].status.contains(" 503 ") && patches[4].body.contains("blob_store_refused")
        );
        // The server rejects any nonempty piece at total; 204 proves that
        // the resumed piece only finalized the bytes it already held.
        assert!(patches[5].status.contains(" 204 "));
        assert!(patches[2].at.duration_since(patches[1].at) >= Duration::from_secs(1));
        let heads = seen.iter().filter(|row| row.request.starts_with(HEAD));
        assert_eq!(heads.count(), 5);
    }

    refuse(&proxy, 422, "upload_offset_missing", None, false);
    assert_eq!(
        ana.upload_sealed(&pair.ana_chat, "bad", &fixture.staged, &fixture.sealed)
            .await,
        failed("bad"),
    );

    for _ in 0..4 {
        refuse(&proxy, 429, "rate_limited", Some(0), false);
    }
    assert_eq!(
        ana.upload_sealed(&pair.ana_chat, "limited", &fixture.staged, &fixture.sealed)
            .await,
        interrupted("limited"),
    );
    let blob = done(ana.resume_upload("limited").await, "limited");
    assert_eq!(blob.digest, Some(fixture.sealed.digest));
}
