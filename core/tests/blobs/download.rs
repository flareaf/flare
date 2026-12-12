//! Downloads against a real cell: resume, gone, tampered, and a complete part finished locally (docs/guidelines/delivery.md D13; docs/guidelines/envelopes.md E1).

use super::*;
use flare_core::blob::Download;
use flare_core::blob::crypto::open_file;
use flare_core::codec::sha256;
use support::eventually;

const GET: &str = "GET /v1/blobs/";

fn served(proxy: &Proxy, status: &str) -> bool {
    let seen = proxy.seen.lock().unwrap();
    seen.iter()
        .any(|row| row.request.starts_with(GET) && row.signed && row.status.contains(status))
}

#[tokio::test]
async fn an_unknown_blob_is_gone() {
    let mut pair = Pair::on("relay").await;
    let proxy = Proxy::start(pair.cell.port).await;
    pair.ben.addr.base.clone_from(&proxy.base);
    let (ben, _) = pair.ben.open();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let blob = BlobRef {
        blob_id: format!("aaaaaaaaaaaaaaaaaaaaaaaaaa@{}", pair.cell.addr.host),
        key: [0; 32],
        digest: None,
        plain_len: 0,
    };
    assert_eq!(
        ben.download_blob(&pair.ben_chat, "get", &blob, &dest).await,
        Download::Gone
    );
    assert!(!dir.path().join("blob.part").exists());
    assert!(!dest.exists());
    assert!(served(&proxy, " 404 "));
}

#[tokio::test]
async fn a_member_downloads_the_ciphertext_and_opens_it() {
    let mut pair = Pair::on("keep").await;
    let proxy = Proxy::start(pair.cell.port).await;
    pair.ben.addr.base.clone_from(&proxy.base);
    let fixture = fixture(1_200_000);
    let blob = pair.uploaded(&fixture).await;
    let (ben, events) = pair.ben.open();
    let stream = fs::read(&fixture.staged).unwrap();
    for (id, held, status) in [("partial", 37, 206), ("ignored", 37, 200)] {
        let dest = fixture.dir.path().join(id);
        let part = fixture.dir.path().join(format!("{id}.part"));
        if status == 200 {
            fs::write(&part, [0; 37]).unwrap();
            proxy.fault(GET, BlobFault::IgnoreRange);
        } else {
            fs::write(&part, &stream[..held]).unwrap();
        }
        assert_eq!(
            ben.download_blob(&pair.ben_chat, id, &blob, &dest).await,
            Download::Done {
                transfer_id: id.to_owned()
            },
        );
        assert!(!part.exists());
        assert_eq!(Some(sha256(&fs::read(&dest).unwrap())), blob.digest);
        let expected = format!("bytes={held}-");
        let status = format!(" {status} ");
        let seen = proxy.seen.lock().unwrap();
        let last = seen
            .iter()
            .rev()
            .find(|row| row.request.starts_with(GET))
            .unwrap();
        assert!(last.signed && last.status.contains(&status));
        assert_eq!(last.range.as_deref(), Some(expected.as_str()));
    }
    let out = fixture.dir.path().join("caller-output");
    let src = fixture.dir.path().join("partial");
    assert_eq!(open_file(&src, &out, &blob.key).unwrap(), 1_200_000);
    assert!(fs::read(out).unwrap() == payload(1_200_000));
    let progress: Vec<_> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            Event::Progress {
                transfer_id,
                done,
                total,
            } if transfer_id == "partial" => Some((*done, *total)),
            _ => None,
        })
        .collect();
    let total = fixture.sealed.sealed_len;
    assert_eq!(progress, [(37, total), (MIB, total), (total, total)]);
}

#[tokio::test]
async fn a_blob_every_member_read_is_gone() {
    let mut pair = Pair::on("relay").await;
    let proxy = Proxy::start(pair.cell.port).await;
    pair.ben.addr.base.clone_from(&proxy.base);
    let fixture = fixture(100);
    let blob = pair.uploaded(&fixture).await;
    let (ben, _) = pair.ben.open();
    let dest = fixture.dir.path().join("first");
    assert!(matches!(
        ben.download_blob(&pair.ben_chat, "first", &blob, &dest)
            .await,
        Download::Done { .. }
    ));
    let repeated = fixture.dir.path().join("again");
    eventually(
        "the cell records the final byte of the signed read",
        || async {
            (ben.download_blob(&pair.ben_chat, "again", &blob, &repeated)
                .await
                == Download::Gone)
                .then_some(())
        },
    )
    .await;
    assert!(served(&proxy, " 410 "));
}

#[tokio::test]
async fn a_wrong_digest_is_refused_and_leaves_nothing() {
    let pair = Pair::on("relay").await;
    let fixture = fixture(100);
    let mut blob = pair.uploaded(&fixture).await;
    blob.digest.as_mut().unwrap()[0] ^= 1;
    let (ben, _) = pair.ben.open();
    let dest = fixture.dir.path().join("bad");
    assert_eq!(
        ben.download_blob(&pair.ben_chat, "bad", &blob, &dest).await,
        Download::Tampered
    );
    assert!(!dest.exists());
    assert!(!fixture.dir.path().join("bad.part").exists());
}

#[tokio::test]
async fn a_complete_part_finishes_after_the_cell_ended_the_blob() {
    let mut pair = Pair::on("relay").await;
    let proxy = Proxy::start(pair.cell.port).await;
    pair.ben.addr.base.clone_from(&proxy.base);
    let fixture = fixture(100);
    let blob = pair.uploaded(&fixture).await;
    let (ben, _) = pair.ben.open();
    let dest = fixture.dir.path().join("kept");
    assert!(matches!(
        ben.download_blob(&pair.ben_chat, "kept", &blob, &dest)
            .await,
        Download::Done { .. }
    ));
    let probe = fixture.dir.path().join("probe");
    eventually("the cell ends the blob after the read", || async {
        (ben.download_blob(&pair.ben_chat, "probe", &blob, &probe)
            .await
            == Download::Gone)
            .then_some(())
    })
    .await;
    let part = fixture.dir.path().join("kept.part");
    fs::rename(&dest, &part).unwrap();
    let reads = |proxy: &Proxy| {
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.request.starts_with(GET))
            .count()
    };
    let before = reads(&proxy);
    assert_eq!(
        ben.download_blob(&pair.ben_chat, "kept", &blob, &dest)
            .await,
        Download::Done {
            transfer_id: "kept".to_owned()
        }
    );
    assert!(!part.exists());
    assert_eq!(Some(sha256(&fs::read(&dest).unwrap())), blob.digest);
    assert_eq!(
        reads(&proxy),
        before,
        "a complete part asks the cell nothing"
    );
}
