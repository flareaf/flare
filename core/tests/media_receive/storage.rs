//! Ciphertext cache, relay refusal and native-only Save journeys
//! (docs/guidelines/delivery.md D11–D13; envelopes.md E2–E3; wireframe 9.4).

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use flare_core::blob::BlobError;
use flare_core::codec::sha256;
use flare_core::outcome::{
    AttachmentState, DeleteForMe, DownloadAttachment, ForwardMedia, MessageState, ServerInfo,
};
use rusqlite::{Connection, OpenFlags};

use super::fixture::{Pair, Part, Trace, VIDEO, local_db, payload, saved_row, wait_attachment};
use crate::support::proxy::Proxy;
use crate::support::{Cell, eventually};

#[tokio::test]
async fn gone_after_relay() {
    let (pair, proxy) = Pair::traced("relay", Trace::Sender).await;
    let (id, _) = pair.photo().await;
    wait_attachment(&pair.ana.core, &pair.from, &id, 0, AttachmentState::Cached).await;
    wait_attachment(&pair.ben.core, &pair.to, &id, 0, AttachmentState::Cached).await;

    let own = saved_row(&pair.sender, &pair.from, &id, 0);
    let db = Connection::open_with_flags(pair.cell.database(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    db.busy_timeout(std::time::Duration::from_secs(2)).unwrap();
    eventually("the cell counts Ben's completed signed read", || async {
        db.query_row(
            "SELECT state = 'gone' OR (readers = 1 AND reads = 1)
             FROM blobs WHERE blob_id = ?1",
            [&own.blob_id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(())
    })
    .await;
    fs::remove_file(own.path.unwrap()).unwrap();
    let core = &pair.ana.core;
    assert!(core.media_source(&pair.from, &id, 0).await.is_none());
    assert_eq!(
        core.download_attachment(&pair.from, &id, 0).await,
        DownloadAttachment::Queued
    );
    wait_attachment(core, &pair.from, &id, 0, AttachmentState::Gone).await;
    assert_eq!(blob_replies(&proxy, &own.blob_id), [410]);
    assert_eq!(
        core.download_attachment(&pair.from, &id, 0).await,
        DownloadAttachment::Gone
    );
}

#[tokio::test]
async fn unknown_blob_is_gone() {
    let (pair, proxy) = Pair::traced("keep", Trace::Receiver).await;
    let video = payload(80 * 1024);
    let id = pair
        .send(
            &[Part::named("clip.mp4", VIDEO, &video)],
            "The blob will not be found",
        )
        .await;
    let core = &pair.ben.core;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Remote).await;

    // Keep the genuine received row but point it at a syntactically valid
    // id that was never uploaded to this isolated cell.
    let mut unknown = saved_row(&pair.receiver, &pair.to, &id, 0).blob_id;
    let first = if unknown.starts_with('a') { "b" } else { "a" };
    unknown.replace_range(..1, first);
    assert_eq!(
        local_db(&pair.receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .execute(
                "UPDATE attachments SET blob_id = ?1 WHERE chat_id = ?2 AND message_id = ?3 AND idx = 0",
                (&unknown, &pair.to, &id),
            )
            .unwrap(),
        1
    );
    assert_eq!(
        core.download_attachment(&pair.to, &id, 0).await,
        DownloadAttachment::Queued
    );
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Gone).await;
    assert!(core.media_source(&pair.to, &id, 0).await.is_none());
    assert_eq!(
        core.download_attachment(&pair.to, &id, 0).await,
        DownloadAttachment::Gone
    );
    assert_eq!(blob_replies(&proxy, &unknown), [404]);
}

#[tokio::test]
async fn sender_views_own_photo() {
    let (pair, proxy) = Pair::traced("keep", Trace::Sender).await;
    let (id, photo) = pair.photo().await;
    let core = &pair.ana.core;
    let sent = wait_attachment(core, &pair.from, &id, 0, AttachmentState::Cached).await;
    assert_eq!(sent.state, MessageState::Sent);
    let source = core.media_source(&pair.from, &id, 0).await.unwrap();
    assert_eq!(source.read_range(0, source.plain_len - 1).unwrap(), photo);
    let own = saved_row(&pair.sender, &pair.from, &id, 0);
    assert!(blob_replies(&proxy, &own.blob_id).is_empty());
}

#[tokio::test]
async fn tampered_cache_fails() {
    let pair = Pair::start().await;
    let (id, _) = pair.photo().await;
    let core = &pair.ben.core;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    let source = core.media_source(&pair.to, &id, 0).await.unwrap();
    let path = saved_row(&pair.receiver, &pair.to, &id, 0).path.unwrap();

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    // Corrupt the second chunk, so a range that begins in the intact first
    // chunk must still return no plaintext rather than the valid prefix.
    let offset = 16 + (65_536 + 16) + 33;
    file.seek(SeekFrom::Start(offset)).unwrap();
    let mut byte = [0];
    file.read_exact(&mut byte).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&[byte[0] ^ 1]).unwrap();
    assert!(matches!(
        source.read_range(65_520, 65_560),
        Err(BlobError::Tampered)
    ));
}

#[tokio::test]
async fn cache_has_no_plaintext() {
    let (pair, proxy) = Pair::traced("keep", Trace::Receiver).await;
    let (id, photo) = pair.photo().await;
    let core = &pair.ben.core;
    wait_attachment(core, &pair.to, &id, 0, AttachmentState::Cached).await;
    wait_attachment(&pair.ana.core, &pair.from, &id, 0, AttachmentState::Cached).await;
    let source = core.media_source(&pair.to, &id, 0).await.unwrap();
    let row = saved_row(&pair.receiver, &pair.to, &id, 0);
    let cached = row.path.unwrap();
    let cache_dir = pair.receiver.dir.path().join("media");
    assert_eq!(cached.parent(), Some(cache_dir.as_path()));
    let sealed = fs::read(&cached).unwrap();
    assert_eq!(sealed.len() as u64, source.sealed_len);
    assert_eq!(row.digest.as_slice(), sha256(&sealed).as_slice());

    let chosen = tempfile::tempdir().unwrap();
    let saved = chosen.path().join(source.name.as_deref().unwrap());
    let mut sink = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&saved)
        .unwrap();
    source.copy_plain(&mut sink).unwrap();
    drop(sink);
    assert_eq!(fs::read(&saved).unwrap(), photo);
    for device in [&pair.sender, &pair.receiver] {
        assert_no_plaintext(device.dir.path(), &photo);
    }

    // A different sidecar on the same install covers the persisted capability
    // and pre-sweep expiry independently of the copy that was explicitly saved.
    let (private, _) = pair.photo().await;
    wait_attachment(core, &pair.to, &private, 0, AttachmentState::Cached).await;
    assert_eq!(
        core.delete_for_me(&pair.to, std::slice::from_ref(&id))
            .await,
        DeleteForMe::Deleted { count: 1 }
    );
    assert!(
        !core
            .media_source_is_current(&pair.to, &id, 0, source.stamp())
            .await
    );
    eventually("the forgotten cache file is collected", || async {
        (!cached.exists()).then_some(())
    })
    .await;
    assert_eq!(fs::read(saved).unwrap(), photo);
    offline_capability_and_expiry(pair, &proxy, &private).await;
}

async fn offline_capability_and_expiry(pair: Pair, proxy: &Proxy, id: &str) {
    let Pair {
        ben,
        mut receiver,
        cell,
        to,
        ..
    } = pair;
    ben.stop().await;

    // The stopped app observes the public description of the same logical
    // cell with the feature off. No account data from the second process is used.
    let off =
        Cell::start_with(&[("FLARE_CELL_HOST", &cell.addr.host), ("FLARE_MEDIA", "off")]).await;
    let base = std::mem::replace(&mut receiver.addr.base, off.addr.base.clone());
    let (refresh, _) = receiver.open();
    assert!(matches!(
        refresh.server_info().await,
        ServerInfo::Known { media: false, .. }
    ));
    drop(refresh);
    drop(off);
    receiver.addr.base = base;

    let traffic = || {
        proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|item| {
                item.request.starts_with("GET /v1/cell ")
                    || item.request.starts_with("GET /v1/blobs/")
            })
            .count()
    };
    let before = traffic();
    let (offline, _) = receiver.open();
    assert!(matches!(
        offline.cached_server_info(),
        ServerInfo::Known { media: false, .. }
    ));
    assert!(offline.media_source(&to, id, 0).await.is_none());
    assert_eq!(
        offline.download_attachment(&to, id, 0).await,
        DownloadAttachment::MediaOff
    );
    assert_eq!(
        offline.forward_media(&to, id, &[]).await,
        ForwardMedia::MediaOff
    );
    assert_eq!(
        traffic(),
        before,
        "cached capability gates do not contact the cell"
    );

    assert!(matches!(
        offline.server_info().await,
        ServerInfo::Known { media: true, .. }
    ));
    let source = offline.media_source(&to, id, 0).await.unwrap();
    let expired_path = saved_row(&receiver, &to, id, 0).path.unwrap();
    assert!(
        offline
            .media_source_is_current(&to, id, 0, source.stamp())
            .await
    );
    // Move only this fixture's deadline with no loop running: the source
    // must deny access even before the asynchronous expiration sweep runs.
    assert_eq!(
        local_db(&receiver, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .execute(
                "UPDATE messages SET expires_at = 1 WHERE chat_id = ?1 AND id = ?2",
                (&to, id),
            )
            .unwrap(),
        1
    );
    assert!(offline.media_source(&to, id, 0).await.is_none());
    assert!(
        !offline
            .media_source_is_current(&to, id, 0, source.stamp())
            .await
    );
    assert!(
        expired_path.exists(),
        "authorization refused the source while the ciphertext still existed"
    );
    drop(offline);
    let restarted = receiver.start();
    eventually("startup collects the expired media", || async {
        (!expired_path.exists()).then_some(())
    })
    .await;
    assert!(restarted.core.media_source(&to, id, 0).await.is_none());
}

fn blob_replies(proxy: &Proxy, id: &str) -> Vec<u16> {
    let request = format!("GET /v1/blobs/{id} ");
    proxy
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.signed && seen.request.starts_with(&request))
        .map(|seen| {
            seen.status
                .split_ascii_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect()
}

fn assert_no_plaintext(dir: &Path, payload: &[u8]) {
    let witnesses = [
        &payload[..64],
        &payload[65_528..65_592],
        &payload[payload.len() - 64..],
    ];
    scan(dir, &witnesses);
}

fn scan(dir: &Path, witnesses: &[&[u8]]) {
    for entry in dir.read_dir().unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let path = entry.path();
        if kind.is_dir() {
            scan(&path, witnesses);
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap();
            assert!(
                !bytes.windows(64).any(|window| witnesses.contains(&window)),
                "found a plaintext witness under the device directory: {path:?}"
            );
        }
    }
}
