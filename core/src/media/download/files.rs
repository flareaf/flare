//! Files owned by bound cache transfers (docs/guidelines/envelopes.md E2;
//! docs/guidelines/delivery.md D11–D13; wireframe 9.3).

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::cache_event;
use crate::blob::{BlobError, BlobRef, padme};
use crate::codec::new_id;
use crate::media::cache_access::{owned_directory, owned_file_name, owned_path};
use crate::outcome::{AttachmentState, Event};
use crate::session::{Failure, Session};
use crate::store::StoreError;
use crate::store::attachments::incoming::File;
use crate::store::attachments::{incoming, outgoing};

const GC_PAGE: usize = 64;

pub(crate) enum Prepared {
    Partial,
    Complete,
}

pub(crate) fn prepare(path: &Path) -> Result<Prepared, BlobError> {
    if regular_or_missing(path)? {
        return Ok(Prepared::Complete);
    }
    // Create our partial under the session lock. The common blob downloader
    // will open it, not create it later after a cache deletion has started.
    let part = part_path(path);
    if !regular_or_missing(&part)? {
        fs::create_dir_all(path.parent().ok_or(BlobError::Io)?)?;
        let mut open = fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        open.open(part)?;
    }
    Ok(Prepared::Partial)
}

/// Verify a completed rename that outlived an interrupted database settlement.
/// The relay may already have discarded the blob after the original read.
pub(crate) async fn recover(path: &Path, blob: &BlobRef) -> Result<(), BlobError> {
    let sealed_len = padme::sealed_len(blob.plain_len);
    let digest = blob.digest.ok_or(BlobError::Tampered)?;
    let mut file = tokio::fs::File::open(path).await?;
    if file.metadata().await?.len() != sealed_len {
        return Err(BlobError::Tampered);
    }
    let mut hash = Sha256::new();
    let mut remaining = sealed_len;
    let mut buffer = vec![0; (64 * 1024).min(sealed_len) as usize];
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count]).await?;
        hash.update(&buffer[..count]);
        remaining -= count as u64;
    }
    if <[u8; 32]>::from(hash.finalize()) != digest {
        return Err(BlobError::Tampered);
    }
    Ok(())
}

pub(crate) async fn persist(path: &Path) -> Result<(), BlobError> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .await?
        .sync_all()
        .await?;
    #[cfg(unix)]
    tokio::fs::File::open(path.parent().ok_or(BlobError::Io)?)
        .await?
        .sync_all()
        .await?;
    Ok(())
}

pub(super) fn discard(path: &Path) -> bool {
    // Remove the source first: an in-flight rename cannot recreate the final
    // name after we have removed both, even if the async task was cancelled.
    let part = remove_file(&part_path(path));
    let sealed = remove_file(path);
    part && sealed
}

pub(super) fn collect(session: &mut Session, dir: &Path, active: &[&str]) -> Result<bool, Failure> {
    let mut garbage = incoming::garbage(session.store.conn(), dir, active, GC_PAGE)?;
    if !garbage.is_empty() && !owned_directory(dir) {
        return Ok(true);
    }
    let mut again = garbage.len() == GC_PAGE;
    garbage.retain(|(transfer, path)| {
        let removed = owned_file_name(dir, transfer, path) && discard(path);
        again |= !removed;
        removed
    });
    if !garbage.is_empty() {
        session.store.tx(|tx| {
            for (transfer, _) in garbage {
                outgoing::garbage_done(tx, &transfer)?;
            }
            Ok(())
        })?;
    }
    Ok(again)
}

/// Handle process death before a state save or deletion sweep. Do not touch
/// a running transfer, even when its row was just deleted or replaced.
pub(super) fn sweep(session: &Session, dir: &Path, active: &[&str]) -> Result<bool, Failure> {
    if !owned_directory(dir) {
        return Ok(false);
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(true),
        Err(_) => return Ok(false),
    };
    let named: HashSet<_> = incoming::named_paths(session.store.conn())?
        .into_iter()
        .collect();
    let mut clean = true;
    for entry in entries {
        let Ok(entry) = entry else {
            clean = false;
            continue;
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let base = name
            .strip_suffix(".sealed.part")
            .map(|transfer| dir.join(format!("{transfer}.sealed")));
        let sealed = base.as_deref().unwrap_or(&path);
        let Some(transfer) = sealed.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if !active.contains(&transfer)
            && !named.contains(sealed)
            && owned_file_name(dir, transfer, sealed)
        {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => (),
                Ok(_) => clean &= remove_file(&path),
                Err(error) => clean &= error.kind() == ErrorKind::NotFound,
            }
        }
    }
    Ok(clean)
}

fn regular_or_missing(path: &Path) -> Result<bool, BlobError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(BlobError::Tampered),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn remove_file(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) => error.kind() == ErrorKind::NotFound,
    }
}

/// Bind each due row to its owned names before any network I/O; a newly
/// bound row is told as downloading.
pub(super) fn bind_due(
    tx: &Connection,
    candidates: Vec<File>,
    dir: &Path,
    me: &[u8; 32],
) -> Result<Vec<(File, Option<Event>)>, StoreError> {
    let mut work = Vec::with_capacity(candidates.len());
    for mut file in candidates {
        let event = if file.state == AttachmentState::Downloading {
            None
        } else {
            if !bind_file(tx, &mut file, dir)? {
                continue;
            }
            file.state = AttachmentState::Downloading;
            Some(cache_event(tx, file.chat_id.clone(), &file.message_id, me)?)
        };
        work.push((file, event));
    }
    Ok(work)
}

fn bind_file(tx: &Connection, file: &mut File, dir: &Path) -> Result<bool, StoreError> {
    if let Some((transfer, path)) = file.transfer_id.as_deref().zip(file.path.as_deref()) {
        if !owned_path(dir, transfer, path) {
            return Err(StoreError::Db);
        }
        return incoming::bind(tx, file, transfer, path);
    }
    let transfer = new_id();
    let path = dir.join(format!("{transfer}.sealed"));
    if !owned_path(dir, &transfer, &path) {
        return Err(StoreError::Db);
    }
    if !incoming::bind(tx, file, &transfer, &path)? {
        return Ok(false);
    }
    file.transfer_id = Some(transfer);
    file.path = Some(path);
    Ok(true)
}

/// Whether the part already holds every sealed byte: the downloader then
/// checks it on disk and asks the relay nothing (D13).
pub(super) fn part_complete(path: &Path, blob: &BlobRef) -> bool {
    fs::symlink_metadata(part_path(path))
        .is_ok_and(|meta| meta.is_file() && meta.len() == padme::sealed_len(blob.plain_len))
}

pub(crate) fn part_path(path: &Path) -> PathBuf {
    path.with_extension("sealed.part")
}
