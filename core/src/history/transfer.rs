//! History uses ordinary padded blobs with uncounted token reads, never
//! writes plaintext outside SQLCipher (delivery.md D11–D13; envelopes.md E2).

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tokio::sync::OwnedRwLockReadGuard;
use zeroize::Zeroizing;

use crate::blob::{Auth, BlobError, BlobRef, Sink, Source, crypto, download, upload};
use crate::session::Net;

use super::archive::Archive;
use super::pointer::HistoryPointer;

#[derive(Clone, Copy, Debug)]
pub(super) enum TransferError {
    Retry(u64),
    Gone,
    Invalid,
}

impl From<BlobError> for TransferError {
    fn from(error: BlobError) -> Self {
        match error {
            BlobError::Unreachable | BlobError::Interrupted | BlobError::Io => Self::Retry(3),
            BlobError::Gone => Self::Gone,
            BlobError::Refused {
                status: 401 | 408 | 409 | 429 | 500 | 502 | 503 | 504,
                retry_after,
                ..
            } => Self::Retry(retry_after.unwrap_or(3).max(1)),
            BlobError::Refused { .. } | BlobError::Tampered | BlobError::Store => Self::Invalid,
        }
    }
}

/// Only one export runs per install. A crash leaves ciphertext with no
/// persisted file key; the next export replaces that abandoned staging file.
struct CipherFile {
    path: PathBuf,
    _files: OwnedRwLockReadGuard<()>,
}

impl Drop for CipherFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn clear_staged(dir: &Path) -> Result<(), BlobError> {
    match fs::remove_file(dir.join("history-upload.sealed")) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(BlobError::Io),
        _ => Ok(()),
    }
}

fn stage(
    dir: &Path,
    archive: Archive,
    files: OwnedRwLockReadGuard<()>,
) -> Result<(CipherFile, crypto::Sealed), TransferError> {
    clear_staged(dir)?;
    let file = CipherFile {
        path: dir.join("history-upload.sealed"),
        _files: files,
    };
    let plain = Zeroizing::new(archive.encode().map_err(|_| TransferError::Invalid)?);
    drop(archive);
    let sealed = crypto::seal_reader_to_file(plain.as_slice(), plain.len() as u64, &file.path)?;
    Ok((file, sealed))
}

pub(super) async fn send(
    net: &Net,
    auth: &Auth,
    dir: PathBuf,
    target: &str,
    subject: &[u8; 32],
    archive: Archive,
    files: OwnedRwLockReadGuard<()>,
) -> Result<HistoryPointer, TransferError> {
    let (file, sealed) = tokio::task::spawn_blocking(move || stage(&dir, archive, files))
        .await
        .map_err(|_| TransferError::Invalid)??;
    let reserved = upload::reserve(net, auth, sealed.sealed_len).await?;
    upload::fill(
        net,
        &reserved,
        Source::File(&file.path),
        sealed.sealed_len,
        &|_, _| {},
    )
    .await?;
    let blob = BlobRef {
        blob_id: reserved.blob_id,
        key: sealed.key,
        digest: Some(sealed.digest),
        plain_len: sealed.plain_len,
    };
    HistoryPointer::seal(target, subject, &blob).ok_or(TransferError::Invalid)
}

pub(super) async fn receive(
    net: &Net,
    auth: &Auth,
    blob: BlobRef,
) -> Result<Archive, TransferError> {
    let mut plain = Zeroizing::new(Vec::new());
    download::fetch(net, auth, &blob, Sink::Bytes(&mut plain), &|_, _| {}).await?;
    tokio::task::spawn_blocking(move || Archive::decode(&plain).map_err(|_| TransferError::Invalid))
        .await
        .map_err(|_| TransferError::Invalid)?
}
