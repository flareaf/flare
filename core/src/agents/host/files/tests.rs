//! A file draft is sealed from its source once, into a staged ciphertext
//! file, and describes the exact attachment sent on approval
//! (docs/guidelines/envelopes.md E2; delivery.md D11–D13; ARCHITECTURE.md §6).

use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

use super::draft::{pointer, staged_file};
use super::*;
use crate::agents::held_preview::FileDraft;
use crate::agents::host::HostSource;
use crate::blob::crypto::{Sealed, open_file};
use crate::blob::padme::sealed_len;
use crate::codec::{b64url, sha256, unb64url};
use crate::content::DocumentMeta;
use crate::store::Store;
use crate::store::host_files::{MAX_UNSETTLED, Payload, staged};

const BLOB: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa@cell.example";
const REVIEW_BLOB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbba@cell.example";

/// Three chunks and a partial fourth, with a marker that must never reach disk.
fn source(dir: &std::path::Path) -> Result<(std::fs::File, Vec<u8>), std::io::Error> {
    let mut bytes = vec![0u8; 3 * 65_536 + 17];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }
    bytes[..18].copy_from_slice(b"PLAINTEXT-MARKER!!");
    let path = dir.join("source.bin");
    std::fs::write(&path, &bytes)?;
    Ok((std::fs::File::open(path)?, bytes))
}

fn store(dir: &Path) -> Result<Store, &'static str> {
    Store::open(&dir.join("flare.db"), &[42; 32]).map_err(|_| "the store opens")
}

fn take(store: &Store, dir: &Path, id: &str) -> Result<Option<Slot>, &'static str> {
    Slot::take(store.conn(), dir, id).map_err(|_| "the slots are counted")
}

fn slot(store: &Store, dir: &Path, id: &str) -> Result<Slot, &'static str> {
    take(store, dir, id)?.ok_or("a free slot")
}

fn payload(sealed: &Sealed, caption: Option<&str>, document: Option<String>) -> Payload {
    let description = FileDraft::new(" launch.pdf ", "application/pdf", sealed.plain_len, caption);
    Payload {
        preview: serde_json::to_string(&description).unwrap_or_default(),
        sealed: Sealed {
            key: sealed.key,
            digest: sealed.digest,
            plain_len: sealed.plain_len,
            sealed_len: sealed.sealed_len,
        },
        text_format: Some(1),
        document,
        reply_to: None,
    }
}

#[test]
fn a_host_file_streams_to_staged_ciphertext_without_holding_it()
-> Result<(), Box<dyn std::error::Error>> {
    let source_dir = tempfile::tempdir()?;
    let (file, bytes) = source(source_dir.path())?;
    let staging = tempfile::tempdir()?;
    let store = store(staging.path())?;
    let dir = staging.path().join("agent-outgoing");
    let size = bytes.len() as u64;
    let first = slot(&store, &dir, "send-1")?;
    let sealed = seal(&first, HostSource::File(file, size)).map_err(|_| "the source seals")?;
    assert!(dir.join("send-1.sealing").is_file());
    publish(&dir, "send-1").map_err(|_| "published")?;
    drop(first);
    let path = staged_file(&dir, "send-1", sealed_len(size)).map_err(|_| "staged")?;
    assert_eq!(sealed.sealed_len, sealed_len(size));
    // The ciphertext is the only thing on disk: no plaintext, owner-only.
    let ciphertext = std::fs::read(&path)?;
    assert_eq!(sha256(&ciphertext), sealed.digest);
    assert!(!ciphertext.windows(16).any(|w| w == b"PLAINTEXT-MARKER"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        assert_eq!(std::fs::metadata(&dir)?.permissions().mode() & 0o077, 0);
    }
    let opened = source_dir.path().join("opened.bin");
    assert_eq!(open_file(&path, &opened, &sealed.key).ok(), Some(size));
    assert_eq!(std::fs::read(opened)?, bytes);
    // Inline bytes take the same path.
    let second = slot(&store, &dir, "send-2")?;
    let small =
        seal(&second, HostSource::Bytes(b"inline".to_vec())).map_err(|_| "inline bytes seal")?;
    assert_eq!(small.plain_len, 6);
    // Never published: giving the slot back removes what it sealed.
    drop(second);
    assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
    Ok(())
}

#[test]
fn a_file_that_changes_while_sealing_is_refused() -> Result<(), Box<dyn std::error::Error>> {
    let source_dir = tempfile::tempdir()?;
    let staging = tempfile::tempdir()?;
    let store = store(staging.path())?;
    let dir = staging.path().join("agent-outgoing");
    // Shorter than it was when opened: truncated mid-seal.
    let (file, bytes) = source(source_dir.path())?;
    let size = bytes.len() as u64;
    std::fs::OpenOptions::new()
        .write(true)
        .open(source_dir.path().join("source.bin"))?
        .set_len(size - 100)?;
    assert_eq!(
        seal(&slot(&store, &dir, "shrunk")?, HostSource::File(file, size)).err(),
        Some(HostError::FileRefused)
    );
    // Longer than it was when opened: written to while sealing.
    let (mut file, bytes) = source(source_dir.path())?;
    let size = bytes.len() as u64;
    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(source_dir.path().join("source.bin"))?;
    writer.write_all(b"one more")?;
    file.seek(SeekFrom::Start(0))?;
    assert_eq!(
        seal(&slot(&store, &dir, "grown")?, HostSource::File(file, size)).err(),
        Some(HostError::FileRefused)
    );
    // Nothing staged survives a refusal.
    assert_eq!(std::fs::read_dir(&dir)?.count(), 0);
    Ok(())
}

#[test]
fn the_review_copy_and_the_sent_file_share_one_ciphertext() -> Result<(), Box<dyn std::error::Error>>
{
    let bytes = b"ship this exact file".to_vec();
    let staging = tempfile::tempdir()?;
    let store = store(staging.path())?;
    let held = slot(&store, staging.path(), "held")?;
    let sealed = seal(&held, HostSource::Bytes(bytes.clone())).map_err(|_| "seals")?;
    let document = Some(serde_json::to_string(&DocumentMeta {
        long_form: true,
        ..DocumentMeta::default()
    })?);
    let review = pointer(
        payload(&sealed, Some(" ship "), document.clone()),
        REVIEW_BLOB,
    )
    .map_err(|_| "review pointer")?;
    let sent =
        pointer(payload(&sealed, Some(" ship "), document), BLOB).map_err(|_| "sent pointer")?;
    let (copy, file) = (&review.media.attachments[0], &sent.media.attachments[0]);
    assert_eq!(
        (copy.blob_id.as_str(), file.blob_id.as_str()),
        (REVIEW_BLOB, BLOB)
    );
    // One key, one digest: what the sponsor opened is what is sent.
    assert_eq!((&copy.key, &copy.digest), (&file.key, &file.digest));
    assert_eq!(file.digest, b64url(&sealed.digest));
    assert_eq!(file.name.as_deref(), Some("launch.pdf"));
    assert_eq!(
        (file.size, file.media_type.as_str()),
        (20, "application/pdf")
    );
    assert_eq!(
        file.document.as_ref().map(|meta| meta.long_form),
        Some(true)
    );
    assert_eq!(review.media.caption.as_deref(), Some(" ship "));
    assert_eq!((review.text_format, sent.text_format), (Some(1), Some(1)));
    let key = unb64url(&file.key)
        .ok_or("base64 key")?
        .try_into()
        .map_err(|_| "32-byte file key")?;
    let path = staged(staging.path(), "held")
        .ok_or("an id core made")?
        .with_extension("sealing");
    let opened = staging.path().join("opened");
    open_file(&path, &opened, &key).map_err(|_| "opens")?;
    assert_eq!(std::fs::read(opened)?, bytes);
    // A pointer never describes another size than the one sealed.
    let mut wrong = payload(&sealed, None, None);
    wrong.sealed.plain_len += 1;
    assert!(pointer(wrong, BLOB).is_err());
    drop(held);
    Ok(())
}

#[test]
fn a_fifth_unsettled_file_is_busy_before_it_is_sealed() -> Result<(), Box<dyn std::error::Error>> {
    let staging = tempfile::tempdir()?;
    let dir = staging.path().join("agent-outgoing");
    let session = Mutex::new(store(staging.path())?);
    // Five calls at once, each counting under the session lock as
    // `with_session` does, none of them sealed yet.
    let mut taken: Vec<Option<Slot>> = std::thread::scope(|scope| {
        let calls: Vec<_> = (0..5)
            .map(|n| {
                let (session, dir) = (&session, &dir);
                scope.spawn(move || {
                    let store = session.lock().ok()?;
                    Slot::take(store.conn(), dir, &format!("send-{n}"))
                        .ok()
                        .flatten()
                })
            })
            .collect();
        calls
            .into_iter()
            .map(|call| call.join().ok().flatten())
            .collect()
    });
    assert_eq!(
        taken.iter().filter(|slot| slot.is_some()).count() as u64,
        MAX_UNSETTLED
    );
    // The busy one read nothing and left nothing.
    assert!(!dir.exists());
    let store = session.into_inner().map_err(|_| "the store")?;
    assert!(take(&store, &dir, "send-5")?.is_none());
    // A failed or cancelled call gives its slot back.
    taken.retain(Option::is_some);
    taken.pop();
    let freed = slot(&store, &dir, "send-6")?;
    // A staged draft counts as one: three sealing and one staged are four.
    drop(freed);
    store.conn().execute_batch(
        "PRAGMA foreign_keys = OFF;
         INSERT INTO host_files (send_id, chat_id, room, group_id, agent_key, floor, ready,
                                 preview, plain_len, key, digest, phase)
         VALUES ('staged', 'c', x'00', 'g', zeroblob(32), 0, 1, '{}', 1, zeroblob(32),
                 zeroblob(32), 'target');",
    )?;
    assert!(take(&store, &dir, "send-7")?.is_none());
    taken.pop();
    assert!(take(&store, &dir, "send-8")?.is_some());
    Ok(())
}

#[test]
fn a_pdf_is_counted_before_sealing_and_sent_whatever_the_count()
-> Result<(), Box<dyn std::error::Error>> {
    let staging = tempfile::tempdir()?;
    let store = store(staging.path())?;
    let dir = staging.path().join("agent-outgoing");
    let cases = [
        ("thirty", crate::support::pdf::pages(30), Some(30)),
        ("protected", crate::support::pdf::encrypted(3), None),
        ("malformed", b"%PDF-1.7\nnot really".to_vec(), None),
    ];
    for (name, bytes, pages) in cases {
        let path = staging.path().join(format!("{name}.pdf"));
        std::fs::write(&path, &bytes)?;
        let size = bytes.len() as u64;
        let mut source = HostSource::File(std::fs::File::open(&path)?, size);
        assert_eq!(pdf_pages(&mut source, "application/pdf"), pages, "{name}");
        // Counting never stops the send: the whole file still seals, read
        // again from its start.
        let held = slot(&store, &dir, name)?;
        let sealed = seal(&held, source).map_err(|_| "seals after counting")?;
        let opened = staging.path().join(format!("{name}.opened"));
        let sealing = dir.join(format!("{name}.sealing"));
        assert_eq!(open_file(&sealing, &opened, &sealed.key).ok(), Some(size));
        assert_eq!(std::fs::read(opened)?, bytes);
    }
    // Only a PDF is read for pages.
    let mut other = HostSource::Bytes(crate::support::pdf::pages(2));
    assert_eq!(pdf_pages(&mut other, "application/octet-stream"), None);
    Ok(())
}
